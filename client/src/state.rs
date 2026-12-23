use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::protocol::{FileInfo, Message, RoomInfo};

/// Audio configuration for the local client.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    /// Opus-Bitrate in Bit/s; 0 = automatisch aus Kanälen ableiten
    pub bitrate: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            bit_depth: 16,
            channels: 1,
            bitrate: 0,
        }
    }
}

/// Effektive Opus-Bitrate (Bit/s) bestimmen: 0 = automatisch nach Kanalzahl.
pub fn effective_bitrate(configured: u32, channels: u8) -> i32 {
    if configured > 0 {
        configured as i32
    } else if channels <= 1 {
        128_000
    } else {
        256_000
    }
}

/// A file upload that waits for the server's `file_upload_ack`
/// (the server assigns the upload_id).
#[derive(Debug)]
pub struct PendingUpload {
    pub filename: String,
    pub data: Vec<u8>,
}

/// Mutable inner state protected by parking_lot::Mutex.
/// Shared between the UI thread and the tokio network/audio tasks.
#[derive(Debug, Default)]
pub struct InnerState {
    // Connection
    pub connected: bool,
    pub authenticated: bool,
    pub user_id: Option<i64>,
    /// S1: geheimer Auth-Token für ausgehende UDP-Pakete (nie an andere sichtbar).
    pub session_token: Option<u32>,
    /// S1: eigene öffentliche Audio-ID (zum Erkennen eigener zurückgespiegelter Pakete).
    pub audio_id: Option<u32>,
    pub server_name: Option<String>,
    pub nickname: String,
    /// Eigene Rolle laut Server (aus auth_response, ggf. aus der Raumliste
    /// aktualisiert). Maßgeblich für die Admin-Erkennung.
    pub self_role: Option<String>,

    // Rooms
    pub rooms: Vec<RoomInfo>,
    pub current_room_id: Option<i64>,
    /// Passwort, mit dem der aktuelle Raum betreten wurde (falls geschützt).
    /// Wird gemerkt, um den Raum nach einer Wiederverbindung automatisch und
    /// ohne erneute Eingabe wieder betreten zu können.
    pub current_room_password: Option<String>,

    // Audio
    pub muted: bool,
    pub deafened: bool,
    pub loopback: bool,
    pub audio_config: AudioConfig,
    pub capturing: bool,
    pub input_device: Option<String>,
    pub output_device: Option<String>,

    // Lokale (nur für mich geltende) Lautstärke je Nutzer: user_id → Verstärkung
    // (1.0 = normal). Fehlt ein Eintrag, gilt 1.0. Wird per Tastenkürzel am
    // fokussierten Nutzer gesetzt und in der UDP-Empfangsmischung angewandt.
    pub user_volumes: HashMap<i64, f32>,
    // Lokaler Platz je Nutzer im Stereobild: user_id → -1.0 (links) bis 1.0
    // (rechts). Fehlt ein Eintrag, bleibt der Nutzer unverändert in der Mitte.
    pub user_pans: HashMap<i64, f32>,
    // Nur zuhören: beim Raumbeitritt wird das Mikrofon gar nicht erst geöffnet.
    pub listen_only: bool,
    // Zuordnung Audio-Paket-Token → user_id, abgeleitet aus den Räumen
    // (UserInfo.udp_token). Erlaubt es, eingehendes Audio einem Nutzer
    // zuzuordnen, um die lokale Pro-Nutzer-Lautstärke anzuwenden.
    pub token_to_user: HashMap<u32, i64>,

    // WS sender (for sending messages to server)
    pub ws_tx: Option<mpsc::UnboundedSender<Message>>,

    // UDP
    pub udp_socket: Option<Arc<UdpSocket>>,
    pub server_udp_addr: Option<String>,

    // Playback device info (set by playback.rs on start)
    pub playback_device_channels: u16,

    // Audio pipeline shutdown signals
    pub capture_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    pub playback_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    // C1/C4: Stop-Signale für die Owner-Threads der cpal-Streams. cpal::Stream ist
    // !Send und wird deshalb auf einem eigenen Thread gehalten; ein Signal hier
    // beendet den Thread, der den Stream droppt (statt ihn zu leaken).
    pub capture_stream_stop: Option<std::sync::mpsc::Sender<()>>,
    pub playback_stream_stop: Option<std::sync::mpsc::Sender<()>>,

    // File streaming
    pub stream_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    pub streaming_file: bool,

    // Files in the current room (updated on file_list, read by download action)
    pub current_files: Vec<FileInfo>,

    // Upload that waits for the server-assigned upload_id
    pub pending_upload: Option<PendingUpload>,

    // Download accumulator: file_id -> (target path, received bytes)
    pub download_targets: HashMap<i64, (PathBuf, Vec<u8>)>,
}

impl InnerState {
    pub fn room_name(&self, room_id: i64) -> String {
        self.rooms
            .iter()
            .find(|r| r.id == room_id)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| format!("Raum {}", room_id))
    }

    pub fn nickname_of(&self, user_id: i64) -> String {
        for room in &self.rooms {
            if let Some(u) = room.users.iter().find(|u| u.id == user_id) {
                return u.nickname.clone();
            }
        }
        format!("Nutzer {}", user_id)
    }

    /// Lokale Verstärkung für einen Nutzer (1.0 = normal), fehlt = 1.0.
    pub fn user_volume(&self, user_id: i64) -> f32 {
        self.user_volumes.get(&user_id).copied().unwrap_or(1.0)
    }

    /// Platz eines Nutzers im Stereobild (-1.0 links, 1.0 rechts), fehlt = Mitte.
    pub fn user_pan(&self, user_id: i64) -> f32 {
        self.user_pans.get(&user_id).copied().unwrap_or(0.0)
    }

    /// Ein Nutzer hat einen Raum betreten: Raumliste und Token-Zuordnung
    /// nachführen (nötig für Lautstärke und Stereoplatz des Neuen).
    pub fn add_room_user(&mut self, room_id: i64, user: crate::protocol::UserInfo) {
        if let Some(room) = self.rooms.iter_mut().find(|r| r.id == room_id) {
            room.users.retain(|u| u.id != user.id);
            room.users.push(user);
        }
        self.rebuild_token_map();
    }

    /// Gegenstück zu `add_room_user`.
    pub fn remove_room_user(&mut self, room_id: i64, user_id: i64) {
        if let Some(room) = self.rooms.iter_mut().find(|r| r.id == room_id) {
            room.users.retain(|u| u.id != user_id);
        }
        self.rebuild_token_map();
    }

    /// Token→Nutzer-Zuordnung aus den aktuellen Räumen neu aufbauen.
    /// Aufzurufen, sobald sich die Raumliste (und damit die Nutzer-Tokens) ändert.
    pub fn rebuild_token_map(&mut self) {
        self.token_to_user.clear();
        for room in &self.rooms {
            for u in &room.users {
                if let Some(token) = u.udp_token {
                    self.token_to_user.insert(token, u.id);
                }
            }
        }
    }

    /// Ob der angemeldete Nutzer Administrator ist. Maßgeblich ist die vom
    /// Server in der auth_response gelieferte Rolle (`self_role`); beim Login
    /// ist man noch in keinem Raum, daher reicht die Raumliste allein nicht.
    /// Die Raumliste dient nur als Fallback, falls keine Rolle bekannt ist.
    pub fn is_self_admin(&self) -> bool {
        if let Some(role) = &self.self_role {
            return role == "admin";
        }
        let Some(uid) = self.user_id else { return false };
        for room in &self.rooms {
            if let Some(u) = room.users.iter().find(|u| u.id == uid) {
                return u.role == "admin";
            }
        }
        false
    }

    /// Eigene Rolle aus der Raumliste auslesen (falls man in einem Raum ist).
    /// Wird genutzt, um `self_role` bei Live-Rollenänderungen aktuell zu halten.
    pub fn role_in_rooms(&self) -> Option<String> {
        let uid = self.user_id?;
        for room in &self.rooms {
            if let Some(u) = room.users.iter().find(|u| u.id == uid) {
                return Some(u.role.clone());
            }
        }
        None
    }
}

/// Thread-safe application state shared across UI and network tasks.
pub struct AppState {
    pub inner: Mutex<InnerState>,
    /// crossbeam sender for UDP recv task → audio playback
    pub playback_tx: Mutex<Option<crossbeam_channel::Sender<Vec<u8>>>>,
    /// crossbeam receiver for audio playback callback
    pub playback_rx: Mutex<Option<crossbeam_channel::Receiver<Vec<u8>>>>,
    /// Atomic flag: file streaming is active, playback should mix audio
    pub file_streaming: AtomicBool,
    /// Atomic flag: file streaming is paused (no audio is produced while true)
    pub stream_paused: AtomicBool,
    /// Playback volume as f32 bits (0.0 – 1.0), read lock-free in the audio callback
    pub volume_bits: Arc<AtomicU32>,
    /// Microphone volume as f32 bits (0.0 – 2.0), 1.0 = normal
    pub mic_volume_bits: AtomicU32,
    /// Microphone boost flag (when true, doubles effective gain)
    pub mic_boost: AtomicBool,
    /// Effective microphone gain as f32 bits (mic_volume * boost), read lock-free in capture callback
    pub mic_gain_bits: Arc<AtomicU32>,
    /// Lautstärke des gerade gestreamten Datei-Audios als f32-Bits (1.0 = normal,
    /// 0.0–2.0). Gilt für ALLE Hörer, weil sie das gesendete Datei-Audio skaliert
    /// (und das lokale Mithören). Wird lock-frei in der Streaming-Schleife gelesen.
    pub stream_volume_bits: AtomicU32,
    /// Ausstehendes relatives Spulen des Datei-Streams in Sekunden (0 = keins);
    /// die Streaming-Schleife konsumiert den Wert per swap(0).
    pub stream_seek_secs: AtomicI32,
    /// Datei-Stream → Empfangs-Mischer: 20-ms-Blöcke (i16, Wiedergabeformat) zum
    /// lokalen Mithören der gestreamten Datei (der Server schickt sie nicht
    /// zurück). Wird im UDP-Empfangs-/Mischtakt mit eingehendem Audio gemischt.
    /// Quelle je Block: `SOURCE_MIC` (Loopback-Mithören) oder `SOURCE_FILE`
    /// (gestreamte Datei) — beide bekommen im Mischer eine eigene Schlange.
    pub local_audio_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<(u8, Vec<i16>)>>>,
    /// Rauschunterdrückung 0 (aus) – 4 (sehr stark); lock-frei in der Aufnahme gelesen.
    pub voice_noise: AtomicU8,
    /// Echounterdrückung an/aus.
    pub voice_echo: AtomicBool,
    /// Sprachprozessor der laufenden Aufnahme. Aufnahme (Mikrofon) und
    /// Empfangsmischer (Lautsprecher-Referenz fürs Echo) nutzen dieselbe Instanz.
    pub voice: Mutex<Option<crate::audio::voice::VoiceProcessor>>,
    /// Generationszähler der „gewünschten Verbindung". Jedes Verbinden und jedes
    /// (manuelle wie endgültige) Trennen erhöht ihn. Ein im Backoff wartender
    /// Wiederverbindungs-Task vergleicht den beim Planen gemerkten Wert und
    /// bricht ab, falls er sich geändert hat (z. B. weil der Nutzer in der
    /// Zwischenzeit selbst getrennt hat).
    pub connect_gen: AtomicU64,
    /// Für welche Verbindung (`connect_gen` + 1) `udp_client::announce` gerade
    /// läuft; 0 = für keine.
    pub announcing: AtomicU64,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(InnerState {
                playback_device_channels: 2,
                ..Default::default()
            }),
            playback_tx: Mutex::new(None),
            playback_rx: Mutex::new(None),
            file_streaming: AtomicBool::new(false),
            stream_paused: AtomicBool::new(false),
            volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            mic_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            mic_boost: AtomicBool::new(false),
            mic_gain_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            stream_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            stream_seek_secs: AtomicI32::new(0),
            local_audio_tx: Mutex::new(None),
            // Standard: keine Sprachverarbeitung (in den Audio-Einstellungen einschaltbar).
            voice_noise: AtomicU8::new(0),
            voice_echo: AtomicBool::new(false),
            voice: Mutex::new(None),
            connect_gen: AtomicU64::new(0),
            announcing: AtomicU64::new(0),
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        // bis 2.0 (200 %) — Verstärkung über 1.0 wird in der Wiedergabe geclamped
        self.volume_bits
            .store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    pub fn mic_volume(&self) -> f32 {
        f32::from_bits(self.mic_volume_bits.load(Ordering::Relaxed))
    }

    pub fn mic_boost(&self) -> bool {
        self.mic_boost.load(Ordering::Relaxed)
    }

    pub fn set_mic_volume(&self, v: f32) {
        let v = v.clamp(0.0, 2.0);
        self.mic_volume_bits.store(v.to_bits(), Ordering::Relaxed);
        self.update_mic_gain();
    }

    pub fn set_mic_boost(&self, boost: bool) {
        self.mic_boost.store(boost, Ordering::Relaxed);
        self.update_mic_gain();
    }

    fn update_mic_gain(&self) {
        let v = self.mic_volume();
        let boost = if self.mic_boost() { 2.0 } else { 1.0 };
        let effective = v * boost;
        self.mic_gain_bits
            .store(effective.to_bits(), Ordering::Relaxed);
    }

    /// Lautstärke des Datei-Streams (1.0 = normal).
    pub fn stream_volume(&self) -> f32 {
        f32::from_bits(self.stream_volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_stream_volume(&self, v: f32) {
        self.stream_volume_bits
            .store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    /// Relatives Spulen des Datei-Streams um `delta` Sekunden vormerken
    /// (negativ = zurück). Mehrfaches Drücken summiert sich.
    pub fn request_stream_seek(&self, delta: i32) {
        self.stream_seek_secs.fetch_add(delta, Ordering::Relaxed);
    }

    /// Ausstehendes Spulen abholen und zurücksetzen (von der Streaming-Schleife).
    pub fn take_stream_seek(&self) -> i32 {
        self.stream_seek_secs.swap(0, Ordering::Relaxed)
    }

    /// Aktuelle Einstellungen der Sprachverarbeitung.
    pub fn voice_settings(&self) -> crate::audio::voice::VoiceSettings {
        crate::audio::voice::VoiceSettings {
            noise: self.voice_noise.load(Ordering::Relaxed).min(4),
            echo: self.voice_echo.load(Ordering::Relaxed),
        }
    }

    pub fn set_voice_settings(&self, noise: u8, echo: bool) {
        self.voice_noise.store(noise.min(4), Ordering::Relaxed);
        self.voice_echo.store(echo, Ordering::Relaxed);
    }

    /// Send a protocol message to the server via WebSocket.
    pub fn send_ws(&self, msg: Message) -> Result<(), String> {
        let state = self.inner.lock();
        if let Some(ref tx) = state.ws_tx {
            tx.send(msg)
                .map_err(|e| format!("WebSocket send failed: {}", e))
        } else {
            Err("Nicht verbunden".into())
        }
    }
}
