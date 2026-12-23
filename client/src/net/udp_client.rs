use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::watch;

use crate::protocol::{AudioPacketHeader, build_audio_packet};
use crate::state::AppState;

/// Rate, mit der alles Empfangene dekodiert und gemischt wird. Die Wiedergabe
/// (audio/playback.rs) rechnet davon auf die Rate des Ausgabegeräts um.
pub const PIPELINE_RATE: u32 = 48_000;

/// Start the UDP audio pipeline:
///   1. Bind a local UDP socket
///   2. Spawn a recv task: UDP recv -> Opus decode -> channel convert -> playback_tx
///
/// Audio sending is handled by the capture module (capture.rs).
pub async fn start_udp_audio(
    server_host: &str,
    server_port: u16,
    state: Arc<AppState>,
) -> Result<(watch::Sender<bool>, watch::Sender<bool>), String> {
    let server_addr = format!("{}:{}", server_host, server_port);
    let resolved_addr = resolve_ipv4(&server_addr)?;

    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("UDP bind failed: {}", e))?;

    let local_addr = socket.local_addr().map(|a| a.to_string()).unwrap_or_default();
    let socket = Arc::new(socket);

    tracing::info!("UDP audio: local={}, server={} (resolved={})", local_addr, server_addr, resolved_addr);

    {
        let mut inner = state.inner.lock();
        inner.udp_socket = Some(socket.clone());
        inner.server_udp_addr = Some(resolved_addr.clone());
    }

    let (send_shutdown_tx, _) = watch::channel(false);

    // Kanal für lokal eingespeistes Audio (Loopback-Mithören und gestreamte
    // Datei, je mit ihrer Quellen-ID).
    let (local_tx, mut local_rx) = tokio::sync::mpsc::unbounded_channel::<(u8, Vec<i16>)>();
    *state.local_audio_tx.lock() = Some(local_tx);

    // -- Recv task: UDP -> Opus decode (pro Quelle) -> mischen -> playback --
    let (recv_shutdown_tx, mut recv_shutdown_rx) = watch::channel(false);
    let recv_socket = socket.clone();
    let recv_state = state.clone();

    tokio::spawn(async move {
        let mut buf = [0u8; 65536];
        let mut packets_received: u64 = 0;
        let mut parse_failures: u64 = 0;

        // Ein Opus-Decoder je logischer Quelle: (token, source_id, channels).
        // So verfälschen sich gleichzeitige Ströme desselben Nutzers (Mikro +
        // Datei) nicht gegenseitig den Decoder-Zustand.
        let mut decoders: HashMap<(u32, u8, u8), opus::Decoder> = HashMap::new();
        let mut pcm_out = vec![0i16; 960 * 2];

        // Sample-getakteter Mischer: jede Quelle hat eine eigene Frame-Schlange
        // (bereits im Wiedergabeformat, 20-ms-Frames). Eine selbstkorrigierende
        // 20-ms-Uhr (wie das Datei-Pacing) gibt pro 20 ms GENAU EIN gemischtes
        // Frame aus. Damit hängt die Ausgaberate nicht mehr an der Ankunfts-
        // reihenfolge der Quellen: Zwei gleichzeitige Quellen (z. B. lokales
        // Mithören per Loopback + ein entfernter Nutzer) liefern weiterhin
        // Echtzeit-Tempo, statt den Wiedergabepuffer doppelt schnell zu füllen
        // (das verursachte das Stottern). Jede Schlange puffert ein paar Frames
        // (PRIME) als Mini-Jitterpuffer; der nachgelagerte adaptive Puffer in
        // playback.rs glättet die Geräte-Drift zusätzlich.
        const PRIME_FRAMES: usize = 2; // ~40 ms anpuffern, bevor eine Quelle läuft
        const MAX_QUEUE: usize = 25; // ~500 ms Deckel gegen Drift/Bursts
        const IDLE_RESET_TICKS: u64 = 10; // ~200 ms Stille → Uhr anhalten
        // Lokale Quellen: Loopback (eigenes Mikro) und gestreamte Datei. Sie
        // brauchen getrennte Schlangen — teilten sie sich eine, kämen bei
        // gleichzeitigem Loopback + Streaming 100 statt 50 Frames/s hinein:
        // Überlauf, abwechselnd Mikro- und Datei-Frames, wachsende Verzögerung.
        const LOCAL_TOKEN: u32 = u32::MAX;
        const LOOPBACK_KEY: (u32, u8) = (LOCAL_TOKEN, crate::protocol::SOURCE_MIC);
        let mut sources: HashMap<(u32, u8), Source> = HashMap::new();
        let mut clock: Option<tokio::time::Instant> = None;
        let mut emitted: u64 = 0;
        let mut idle_ticks: u64 = 0;

        loop {
            // Nächster Misch-Tick: wenn die Uhr läuft, exakt bei
            // start + emitted*20 ms (selbstkorrigierend); sonst nie.
            let tick = async {
                match clock {
                    Some(start) => {
                        tokio::time::sleep_until(
                            start + tokio::time::Duration::from_millis(emitted * 20),
                        )
                        .await
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = recv_shutdown_rx.changed() => { break; }

                // Misch-Tick: ein 20-ms-Frame aus allen aktiven Quellen mischen.
                _ = tick => {
                    // Je Quelle: Verstärkung links und rechts aus Lautstärke
                    // und Stereoplatz des Nutzers.
                    let gains: HashMap<u32, Placement> = {
                        let inner = recv_state.inner.lock();
                        sources
                            .keys()
                            .map(|(token, _)| {
                                let g = inner
                                    .token_to_user
                                    .get(token)
                                    .map(|uid| Placement::new(inner.user_volume(*uid), inner.user_pan(*uid)))
                                    .unwrap_or_default();
                                (*token, g)
                            })
                            .collect()
                    };

                    let mut mix: Vec<i32> = Vec::new();
                    // Referenz für die Echounterdrückung: alles, was aus den
                    // Lautsprechern kommt, außer dem eigenen Mithören (das ist
                    // die eigene Stimme — sie darf nicht „weggefiltert" werden).
                    let echo = recv_state.voice_echo.load(std::sync::atomic::Ordering::Relaxed);
                    let mut echo_ref: Vec<i32> = Vec::new();
                    let mut any = false;
                    let dev_ch = recv_state.inner.lock().playback_device_channels.max(1) as usize;
                    for (key, src) in sources.iter_mut() {
                        // Quelle erst starten, wenn sie genug angepuffert hat.
                        if !src.started {
                            if src.queue.len() >= PRIME_FRAMES {
                                src.started = true;
                            } else {
                                continue;
                            }
                        }
                        // Ein Frame entnehmen; ist die Schlange (Jitter) leer,
                        // trägt die Quelle für diesen Tick nichts bei (Stille).
                        if let Some(mut frame) = src.queue.pop_front() {
                            let goal = if key.0 == LOCAL_TOKEN {
                                Placement::default()
                            } else {
                                gains.get(&key.0).copied().unwrap_or_default()
                            };
                            // Vom vorigen Wert weich hinüberblenden, damit
                            // bewegte Nutzer nicht knacken.
                            place(&mut frame, dev_ch, src.placement.unwrap_or(goal), goal);
                            src.placement = Some(goal);
                            mix_add(&mut mix, &frame);
                            if echo && *key != LOOPBACK_KEY {
                                mix_add(&mut echo_ref, &frame);
                            }
                            any = true;
                        }
                    }

                    if !echo_ref.is_empty() {
                        let samples: Vec<i16> =
                            echo_ref.iter().map(|&v| v.clamp(-32768, 32767) as i16).collect();
                        if let Some(vp) = recv_state.voice.lock().as_mut() {
                            vp.process_render(&samples, dev_ch);
                        }
                    }
                    if any {
                        let out = mix_to_bytes(&mix);
                        let tx = recv_state.playback_tx.lock();
                        if let Some(ref tx) = *tx {
                            let _ = tx.try_send(out);
                        }
                        idle_ticks = 0;
                    } else {
                        idle_ticks += 1;
                    }
                    emitted += 1;

                    // Anhaltend keine Daten → Uhr stoppen, Quellen neu anpuffern.
                    if idle_ticks >= IDLE_RESET_TICKS
                        && sources.values().all(|s| s.queue.is_empty())
                    {
                        clock = None;
                        emitted = 0;
                        idle_ticks = 0;
                        sources.retain(|_, s| {
                            s.started = false;
                            !s.queue.is_empty()
                        });
                    }
                }

                // Lokal eingespeistes Audio (Loopback-Mithören oder gestreamte
                // Datei, bereits im Wiedergabeformat).
                Some((source, frame)) = local_rx.recv() => {
                    enqueue_frame(&mut sources, (LOCAL_TOKEN, source), frame, MAX_QUEUE);
                    if clock.is_none() {
                        clock = Some(tokio::time::Instant::now());
                        emitted = 0;
                        idle_ticks = 0;
                    }
                }

                result = recv_socket.recv_from(&mut buf) => {
                    match result {
                        Ok((len, addr)) => {
                            // C3: Nur Audio von der erwarteten Serveradresse annehmen.
                            // Sonst könnte jede Quelle, die den lokalen UDP-Port
                            // erreicht, gefälschte Pakete einschleusen.
                            let expected = recv_state.inner.lock().server_udp_addr.clone();
                            if let Some(ref exp) = expected {
                                if &addr.to_string() != exp {
                                    if packets_received < 5 {
                                        tracing::debug!("UDP recv: verwerfe Paket von unerwarteter Quelle {} (erwartet {})", addr, exp);
                                    }
                                    continue;
                                }
                            }
                            if let Some(header) = AudioPacketHeader::parse(&buf[..len]) {
                                let payload = header.payload(&buf[..len]);

                                // S1: eingehende Pakete tragen (nach dem Server-Rewrite)
                                // die öffentliche Audio-ID des Senders. Zum Erkennen des
                                // eigenen zurückgespiegelten Stroms daher die eigene
                                // audio_id vergleichen, nicht den geheimen Token.
                                let (deafened, own_token) = {
                                    let inner = recv_state.inner.lock();
                                    (inner.deafened, inner.audio_id.unwrap_or(0))
                                };

                                // Eigenen, vom Server zurückgespiegelten Datei-Strom
                                // (Loopback) verwerfen – er wird bereits lokal
                                // mitgehört, sonst doppelt.
                                let own_file = header.token == own_token
                                    && header.source_id == crate::protocol::SOURCE_FILE;

                                if packets_received == 0 {
                                    tracing::info!(
                                        "UDP recv: first packet from {}, len={}, sr={}, ch={}, src={}, bd={}, payload={}, deafened={}",
                                        addr, len, header.sample_rate, header.channels, header.source_id,
                                        header.bit_depth, payload.len(), deafened
                                    );
                                }

                                if !deafened && !own_file && !payload.is_empty() {
                                    let ch = header.channels.max(1);
                                    // Kanalzahl des dekodierten PCM (für die spätere Kanal-
                                    // umrechnung). Bei Opus immer Mono/Stereo.
                                    let mut pcm_ch: u16 = ch as u16;
                                    let pcm: Option<Vec<u8>> = if header.bit_depth == 0 {
                                        // Opus kann nur Mono/Stereo — Header-Kanalzahl
                                        // defensiv auf 2 begrenzen (manche Geräte melden 4+),
                                        // sonst Pufferüberlauf beim Dekodieren → Task-Crash.
                                        let dch = ch.min(2);
                                        pcm_ch = dch as u16;
                                        let key = (header.token, header.source_id, dch);
                                        'opus: {
                                            let decoder = match decoders.entry(key) {
                                                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                                                std::collections::hash_map::Entry::Vacant(e) => {
                                                    let oc = if dch <= 1 { opus::Channels::Mono } else { opus::Channels::Stereo };
                                                    match opus::Decoder::new(PIPELINE_RATE, oc) {
                                                        Ok(d) => e.insert(d),
                                                        Err(err) => {
                                                            // Decoder-Erstellung darf den Netzwerk-Task nicht
                                                            // per Panic beenden — Paket verwerfen statt expect().
                                                            if packets_received < 5 {
                                                                tracing::warn!("UDP recv: Opus decoder creation failed: {}", err);
                                                            }
                                                            break 'opus None;
                                                        }
                                                    }
                                                }
                                            };
                                            // Puffer für ein volles Opus-Frame (bis 120 ms @ 48 kHz
                                            // = 5760 Samples/Kanal), damit decode nie überläuft.
                                            let cap = 5760 * (dch as usize);
                                            if pcm_out.len() < cap {
                                                pcm_out.resize(cap, 0);
                                            }
                                            match decoder.decode(payload, &mut pcm_out[..cap], false) {
                                                Ok(frames) => {
                                                    let total = (frames * (dch as usize)).min(pcm_out.len());
                                                    let mut bytes = Vec::with_capacity(total * 2);
                                                    for &s in &pcm_out[..total] {
                                                        bytes.extend_from_slice(&s.to_le_bytes());
                                                    }
                                                    Some(bytes)
                                                }
                                                Err(e) => {
                                                    if packets_received < 5 {
                                                        tracing::warn!("UDP recv: Opus decode failed: {}", e);
                                                    }
                                                    None
                                                }
                                            }
                                        }
                                    } else {
                                        Some(payload.to_vec())
                                    };

                                    if let Some(pcm_data) = pcm {
                                        let dev_ch = recv_state.inner.lock().playback_device_channels;
                                        let converted = convert_channels(&pcm_data, pcm_ch, dev_ch);
                                        let frame: Vec<i16> = converted
                                            .chunks_exact(2)
                                            .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                            .collect();
                                        let key = (header.token, header.source_id);
                                        enqueue_frame(&mut sources, key, frame, MAX_QUEUE);
                                        if clock.is_none() {
                                            clock = Some(tokio::time::Instant::now());
                                            emitted = 0;
                                            idle_ticks = 0;
                                        }
                                    }
                                }

                                packets_received += 1;
                            } else {
                                parse_failures += 1;
                                if parse_failures <= 3 {
                                    tracing::warn!("UDP recv: failed to parse audio header, len={}, first 4 bytes={:?}",
                                        len, &buf[..len.min(4)]);
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("UDP recv error: {}", e);
                        }
                    }
                }
            }
        }
        tracing::info!("UDP recv task ended, total received: {}, parse failures: {}", packets_received, parse_failures);
    });

    Ok((send_shutdown_tx, recv_shutdown_tx))
}

/// Eine Quelle (Nutzer-Token + Quellen-ID) im sample-getakteten Mischer: eine
/// Schlange fertiger 20-ms-Frames (Wiedergabeformat) plus ein „läuft schon"-
/// Flag, das erst nach dem Anpuffern (PRIME_FRAMES) gesetzt wird.
struct Source {
    queue: std::collections::VecDeque<Vec<i16>>,
    started: bool,
    /// Zuletzt benutzte Verstärkung/Stereoplatz (Startwert der nächsten Blende).
    placement: Option<Placement>,
}

/// Wie eine Quelle ins Stereobild kommt: Verstärkung je Seite und Breite
/// (1.0 = Stereoquelle unverändert, 0.0 = auf einen Punkt zusammengefasst).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    left: f32,
    right: f32,
    width: f32,
}

impl Default for Placement {
    fn default() -> Self {
        Self { left: 1.0, right: 1.0, width: 1.0 }
    }
}

impl Placement {
    /// `pan` von -1.0 (links) bis 1.0 (rechts), gleiche Leistung überall,
    /// Mitte = unverändert.
    fn new(gain: f32, pan: f32) -> Self {
        let pan = if pan.is_finite() { pan.clamp(-1.0, 1.0) } else { 0.0 };
        if pan == 0.0 {
            return Self { left: gain, right: gain, width: 1.0 };
        }
        let angle = (pan + 1.0) * std::f32::consts::FRAC_PI_4;
        Self {
            left: gain * angle.cos() * std::f32::consts::SQRT_2,
            right: gain * angle.sin() * std::f32::consts::SQRT_2,
            width: 1.0 - pan.abs(),
        }
    }
}

/// Verstärkung und Stereoplatz auf ein Frame anwenden, linear von `from` nach
/// `to` geblendet. Bei anderer Kanalzahl als 2 zählt nur die mittlere Lautstärke.
fn place(frame: &mut [i16], channels: usize, from: Placement, to: Placement) {
    if from == Placement::default() && to == from {
        return;
    }
    let channels = channels.max(1);
    let n = (frame.len() / channels).max(1) as f32;
    let clip = |v: f32| v.clamp(-32768.0, 32767.0) as i16;
    for (i, f) in frame.chunks_exact_mut(channels).enumerate() {
        let t = (i + 1) as f32 / n;
        let mix = |a: f32, b: f32| a + (b - a) * t;
        let (l, r, w) = (mix(from.left, to.left), mix(from.right, to.right), mix(from.width, to.width));
        if channels == 2 {
            let mid = (f[0] as f32 + f[1] as f32) / 2.0;
            let side = (f[0] as f32 - f[1] as f32) / 2.0 * w;
            f[0] = clip((mid + side) * l);
            f[1] = clip((mid - side) * r);
        } else {
            let g = ((l * l + r * r) / 2.0).sqrt();
            for s in f.iter_mut() {
                *s = clip(*s as f32 * g);
            }
        }
    }
}

/// Ein 20-ms-Frame in die Schlange der Quelle legen (Schlange bei Bedarf neu
/// anlegen). Über `max_queue` hinaus wird das älteste Frame verworfen — so kann
/// eine schneller als die Mischuhr liefernde Quelle den Speicher nicht fluten.
fn enqueue_frame(
    sources: &mut HashMap<(u32, u8), Source>,
    key: (u32, u8),
    frame: Vec<i16>,
    max_queue: usize,
) {
    let src = sources.entry(key).or_insert_with(|| Source {
        queue: std::collections::VecDeque::new(),
        started: false,
        placement: None,
    });
    src.queue.push_back(frame);
    while src.queue.len() > max_queue {
        src.queue.pop_front();
    }
}

/// Ein Frame in den Misch-Akkumulator addieren (resize bei Bedarf).
/// Begrenzung erfolgt erst in `mix_to_bytes`.
fn mix_add(mix: &mut Vec<i32>, frame: &[i16]) {
    if mix.len() < frame.len() {
        mix.resize(frame.len(), 0);
    }
    for (i, &s) in frame.iter().enumerate() {
        mix[i] += s as i32;
    }
}

/// Misch-Akkumulator zu i16-LE-Bytes (mit Begrenzung) wandeln.
fn mix_to_bytes(mix: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(mix.len() * 2);
    for &v in mix {
        out.extend_from_slice(&(v.clamp(-32768, 32767) as i16).to_le_bytes());
    }
    out
}

/// Resolve a host:port string to a concrete IPv4 SocketAddr string.
fn resolve_ipv4(addr: &str) -> Result<String, String> {
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| format!("Failed to resolve {}: {}", addr, e))?
        .collect();

    for a in &addrs {
        if a.is_ipv4() {
            return Ok(a.to_string());
        }
    }

    addrs
        .first()
        .map(|a| a.to_string())
        .ok_or_else(|| format!("No addresses resolved for {}", addr))
}

/// Convert i16 LE PCM bytes from one channel count to another.
pub fn convert_channels(data: &[u8], from_ch: u16, to_ch: u16) -> Vec<u8> {
    if from_ch == to_ch || from_ch == 0 || to_ch == 0 {
        return data.to_vec();
    }

    let from = from_ch as usize;
    let to = to_ch as usize;

    let sample_count = data.len() / 2;
    let frame_count = sample_count / from;
    let mut output = Vec::with_capacity(frame_count * to * 2);

    for frame in 0..frame_count {
        let base = frame * from * 2;

        if from == 1 && to >= 2 {
            if base + 1 < data.len() {
                let sample_bytes = [data[base], data[base + 1]];
                for _ in 0..to {
                    output.extend_from_slice(&sample_bytes);
                }
            }
        } else if from >= 2 && to == 1 {
            let mut sum: i32 = 0;
            for ch in 0..from {
                let offset = base + ch * 2;
                if offset + 1 < data.len() {
                    sum += i16::from_le_bytes([data[offset], data[offset + 1]]) as i32;
                }
            }
            let avg = (sum / from as i32).clamp(-32768, 32767) as i16;
            output.extend_from_slice(&avg.to_le_bytes());
        } else {
            for ch in 0..to {
                if ch < from {
                    let offset = base + ch * 2;
                    if offset + 1 < data.len() {
                        output.extend_from_slice(&[data[offset], data[offset + 1]]);
                    } else {
                        output.extend_from_slice(&[0, 0]);
                    }
                } else {
                    output.extend_from_slice(&[0, 0]);
                }
            }
        }
    }

    output
}

/// Dem Server beim reinen Zuhören die eigene UDP-Adresse bekannt machen und
/// das NAT-Mapping offen halten: alle fünf Sekunden ein Paket ohne Nutzdaten,
/// solange Verbindung und Sitzung bestehen und kein Mikrofon läuft.
pub fn announce(state: Arc<AppState>) {
    use std::sync::atomic::Ordering::SeqCst;
    let mine = state.connect_gen.load(SeqCst) + 1;
    if state.announcing.swap(mine, SeqCst) == mine {
        return; // läuft für diese Verbindung schon
    }
    tokio::spawn(async move {
        let mut seq = 0u32;
        loop {
            let (socket, addr, token) = {
                let inner = state.inner.lock();
                (inner.udp_socket.clone(), inner.server_udp_addr.clone(), inner.session_token)
            };
            let (Some(socket), Some(addr), Some(token)) = (socket, addr, token) else { break };
            if state.connect_gen.load(SeqCst) + 1 != mine || state.inner.lock().capturing {
                break;
            }
            let _ = send_audio_packet(&socket, &addr, token, seq, 0, 48000, 0, 1, crate::protocol::SOURCE_MIC, &[]).await;
            seq = seq.wrapping_add(1);
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        let _ = state.announcing.compare_exchange(mine, 0, SeqCst, SeqCst);
    });
}

/// Send audio data to the server via UDP.
#[allow(clippy::too_many_arguments)]
pub async fn send_audio_packet(
    socket: &UdpSocket,
    server_addr: &str,
    token: u32,
    seq: u32,
    timestamp_ms: u32,
    sample_rate: u16,
    bit_depth: u8,
    channels: u8,
    source_id: u8,
    data: &[u8],
) -> Result<(), String> {
    let packet = build_audio_packet(token, seq, timestamp_ms, sample_rate, bit_depth, channels, source_id, data);
    socket
        .send_to(&packet, server_addr)
        .await
        .map_err(|e| format!("UDP send failed: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centre_keeps_the_signal() {
        let mut f = vec![1000, -500, 20, 30];
        place(&mut f, 2, Placement::new(1.0, 0.0), Placement::new(1.0, 0.0));
        assert_eq!(f, vec![1000, -500, 20, 30]);
    }

    #[test]
    fn hard_pan_leaves_the_other_side_silent() {
        for (pan, loud, quiet) in [(-1.0, 0, 1), (1.0, 1, 0)] {
            let p = Placement::new(1.0, pan);
            let mut f = vec![1000i16; 8];
            place(&mut f, 2, p, p);
            for c in f.chunks_exact(2) {
                assert!((c[loud] - 1414).abs() <= 1 && c[quiet].abs() <= 1, "{:?}", c);
            }
        }
    }

    #[test]
    fn pan_keeps_the_power() {
        for pan in [-0.7f32, -0.2, 0.4, 0.9] {
            let p = Placement::new(0.5, pan);
            assert!((p.left * p.left + p.right * p.right - 0.5).abs() < 1e-5);
        }
        assert_eq!(Placement::new(1.0, f32::NAN), Placement::default());
    }

    #[test]
    fn changes_are_blended_within_a_frame() {
        let mut f = vec![10000i16; 960 * 2];
        place(&mut f, 2, Placement::new(1.0, -1.0), Placement::new(1.0, 1.0));
        for w in f.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            assert!((w[0][0] - w[1][0]).abs() < 40 && (w[0][1] - w[1][1]).abs() < 40);
        }
        assert!(f[0] > 14000 && f[1919] > 14000);
    }
}
