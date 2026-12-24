//! Interactive TUI for human users to configure vox.
//!
//! Launched via `vox setup`. Provides a modern 2-pane interface with rounded
//! cards, scrollable lists, Speed/Quality/CPU/GPU star ratings, and an in-TUI
//! modal for live model downloads and voice previews.

use std::io::{self, Read, Stdout};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::prelude::*;
use ratatui::widgets::*;

use crate::accel::Acceleration;
use crate::backend;
use crate::config;
use crate::db;

/// All focusable panels in the TUI.
#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Backend,
    Voice,
    Language,
    SttModel,
    Volume,
    Test,
}

const VOLUME_PRESETS: &[&str] = &["0.5", "0.75", "1.0", "1.25", "1.5", "2.0", "3.0"];
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const QWEN_MODELS: &[&str] = &[
    "Qwen/Qwen3-TTS-12Hz-0.6B-Base",
    "Qwen/Qwen3-TTS-12Hz-0.6B-CustomVoice",
    "Qwen/Qwen3-TTS-12Hz-1.7B-Base",
    "Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice",
];

const STT_MODELS: &[&str] = &[
    "openai/whisper-tiny",
    "openai/whisper-base",
    "openai/whisper-small",
    "openai/whisper-medium",
    "openai/whisper-large-v3-turbo",
    "distil-whisper/distil-large-v3",
];

struct BackendMeta {
    name: &'static str,
    tagline: &'static str,
    speed: u8,
    quality: u8,
    cpu: u8,
    gpu: u8,
    gpu_note: &'static str,
    langs: &'static str,
    size: &'static str,
}

fn backend_meta(name: &str) -> BackendMeta {
    match name {
        "pocket" => BackendMeta {
            name: "pocket",
            tagline: "Kyutai FlowLM — ultra-fast CPU voice",
            speed: 5,
            quality: 4,
            cpu: 5,
            gpu: 0,
            gpu_note: "CPU only",
            langs: "English (default)",
            size: "~100M",
        },
        "piper" => BackendMeta {
            name: "piper",
            tagline: "VITS ONNX — lightweight multilingual",
            speed: 5,
            quality: 3,
            cpu: 5,
            gpu: 0,
            gpu_note: "CPU only",
            langs: "Multilingual (non-EN)",
            size: "~60 MB/voice",
        },
        "qwen-native" => {
            let gpu_note = if cfg!(feature = "metal") {
                "Metal active"
            } else if cfg!(feature = "cuda") {
                "CUDA active"
            } else {
                "GPU rec."
            };
            BackendMeta {
                name: "qwen-native",
                tagline: "Qwen3-TTS — expressive + voice cloning",
                speed: if cfg!(any(feature = "metal", feature = "cuda")) {
                    4
                } else {
                    2
                },
                quality: 5,
                cpu: 2,
                gpu: 5,
                gpu_note,
                langs: "Multilingual + Cloning",
                size: "~0.6B",
            }
        }
        "kokoro" => BackendMeta {
            name: "kokoro",
            tagline: "Kokoro-82M — natural open-weights TTS",
            speed: 4,
            quality: 5,
            cpu: 4,
            gpu: 1,
            gpu_note: "ONNX CPU",
            langs: "English / Multi",
            size: "82M",
        },
        "say" => BackendMeta {
            name: "say",
            tagline: "macOS native speech synthesizer",
            speed: 5,
            quality: 2,
            cpu: 5,
            gpu: 0,
            gpu_note: "macOS OS",
            langs: "System voices",
            size: "0 MB",
        },
        _ => BackendMeta {
            name: "unknown",
            tagline: "Custom backend",
            speed: 3,
            quality: 3,
            cpu: 3,
            gpu: 0,
            gpu_note: "-",
            langs: "-",
            size: "-",
        },
    }
}

fn star_line(label: &'static str, rating: u8, note: Option<&'static str>) -> Line<'static> {
    let filled = "★".repeat(rating.min(5) as usize);
    let empty = "☆".repeat(5usize.saturating_sub(rating.min(5) as usize));
    let mut spans = vec![
        Span::styled(label, Style::default().fg(Color::DarkGray)),
        Span::styled(filled, Style::default().fg(Color::Yellow)),
        Span::styled(empty, Style::default().fg(Color::DarkGray)),
    ];
    if let Some(n) = note {
        let color = if n.contains("active") {
            Color::Green
        } else {
            Color::Cyan
        };
        spans.push(Span::styled(format!("  {n}"), Style::default().fg(color)));
    }
    Line::from(spans)
}

struct RunningTask {
    backend: String,
    child: Child,
    rx: Receiver<String>,
    started: Instant,
    tick: usize,
    logs: Vec<String>,
    progress: Option<u16>,
}

/// Strip ANSI CSI escape sequences so child stderr renders cleanly inside ratatui.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
        } else if !c.is_control() || c == ' ' {
            out.push(c);
        }
    }
    out
}

/// Extract an integer percentage (0..=100) from a log/progress line if present.
fn extract_percent(line: &str) -> Option<u16> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'%' && i > 0 {
            let mut start = i;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            if start < i
                && let Ok(pct) = line[start..i].parse::<u16>()
                && pct <= 100
            {
                return Some(pct);
            }
        }
    }
    None
}

enum StatusKind {
    Info,
    Success,
    Error,
}

struct App {
    screen: Screen,
    backends: Vec<&'static str>,
    backend_idx: usize,
    voices: Vec<String>,
    voice_idx: usize,
    languages: Vec<&'static str>,
    lang_idx: usize,
    stt_models: Vec<&'static str>,
    stt_idx: usize,
    volume_idx: usize,
    status: String,
    status_kind: StatusKind,
    running: Option<RunningTask>,
    should_quit: bool,
}

impl App {
    fn new() -> Result<Self> {
        let conn = db::open()?;
        let prefs = db::get_preferences(&conn)?;

        #[allow(unused_mut)]
        let mut backends = vec!["pocket", "piper"];
        #[cfg(feature = "kokoro")]
        backends.push("kokoro");
        backends.push("qwen-native");
        #[cfg(target_os = "macos")]
        backends.push("say");

        let current_backend = prefs.backend.as_deref().unwrap_or(config::DEFAULT_BACKEND);
        let backend_idx = backends
            .iter()
            .position(|b| *b == current_backend)
            .unwrap_or(0);

        let languages: Vec<&str> = config::SUPPORTED_LANGS.to_vec();
        let lang_idx = prefs
            .lang
            .as_deref()
            .and_then(|l| languages.iter().position(|x| *x == l))
            .unwrap_or(0);

        let stt_models: Vec<&str> = STT_MODELS.to_vec();
        let current_stt = prefs.stt_model.as_deref().unwrap_or("openai/whisper-base");
        let stt_idx = stt_models
            .iter()
            .position(|s| *s == current_stt)
            .unwrap_or(1);

        let voices = Self::load_voices(backends[backend_idx]);
        let preferred_entry = if backends[backend_idx] == "qwen-native" {
            prefs.model.as_deref().or(prefs.voice.as_deref())
        } else {
            prefs.voice.as_deref()
        };
        let voice_idx = preferred_entry
            .and_then(|v| voices.iter().position(|x| x == v))
            .unwrap_or(0);

        let volume_idx = VOLUME_PRESETS.iter().position(|x| *x == "1.0").unwrap_or(2);

        Ok(Self {
            screen: Screen::Backend,
            backends,
            backend_idx,
            voices,
            voice_idx,
            languages,
            lang_idx,
            stt_models,
            stt_idx,
            volume_idx,
            status: "Ready — pick a backend, voice/model & STT model, press T to test, S to save."
                .into(),
            status_kind: StatusKind::Info,
            running: None,
            should_quit: false,
        })
    }

    fn load_voices(backend_name: &str) -> Vec<String> {
        if backend_name == "qwen-native" {
            let mut items: Vec<String> = QWEN_MODELS.iter().map(|m| m.to_string()).collect();
            if let Ok(clones) = backend::get_backend(backend_name).and_then(|b| b.list_voices()) {
                for v in clones {
                    if !v.starts_with('(') && !items.contains(&v) {
                        items.push(v);
                    }
                }
            }
            return items;
        }
        backend::get_backend(backend_name)
            .and_then(|b| b.list_voices())
            .unwrap_or_else(|_| vec!["(default)".into()])
    }

    fn selected_backend(&self) -> &str {
        self.backends[self.backend_idx]
    }

    fn selected_lang(&self) -> &str {
        self.languages[self.lang_idx]
    }

    fn selected_voice(&self) -> Option<&str> {
        let v = self.voices.get(self.voice_idx).map(|s| s.as_str())?;
        if v.starts_with('(') || QWEN_MODELS.contains(&v) {
            None
        } else {
            Some(v)
        }
    }

    fn selected_qwen_model(&self) -> Option<&str> {
        if self.selected_backend() != "qwen-native" {
            return None;
        }
        let v = self.voices.get(self.voice_idx).map(|s| s.as_str())?;
        QWEN_MODELS.contains(&v).then_some(v)
    }

    fn selected_stt_model(&self) -> &str {
        self.stt_models[self.stt_idx]
    }

    fn selected_volume(&self) -> f32 {
        VOLUME_PRESETS[self.volume_idx].parse().unwrap_or(1.0)
    }

    fn current_list_len(&self) -> usize {
        match self.screen {
            Screen::Backend => self.backends.len(),
            Screen::Voice => self.voices.len(),
            Screen::Language => self.languages.len(),
            Screen::SttModel => self.stt_models.len(),
            Screen::Volume => VOLUME_PRESETS.len(),
            Screen::Test => 2,
        }
    }

    fn current_idx(&self) -> usize {
        match self.screen {
            Screen::Backend => self.backend_idx,
            Screen::Voice => self.voice_idx,
            Screen::Language => self.lang_idx,
            Screen::SttModel => self.stt_idx,
            Screen::Volume => self.volume_idx,
            Screen::Test => 0,
        }
    }

    fn set_idx(&mut self, idx: usize) {
        match self.screen {
            Screen::Backend => {
                self.backend_idx = idx;
                self.voices = Self::load_voices(self.backends[idx]);
                self.voice_idx = 0;
            }
            Screen::Voice => self.voice_idx = idx,
            Screen::Language => self.lang_idx = idx,
            Screen::SttModel => self.stt_idx = idx,
            Screen::Volume => self.volume_idx = idx,
            Screen::Test => {}
        }
    }

    fn move_up(&mut self) {
        let idx = self.current_idx();
        if idx > 0 {
            self.set_idx(idx - 1);
        }
    }

    fn move_down(&mut self) {
        let idx = self.current_idx();
        let max = self.current_list_len();
        if idx + 1 < max {
            self.set_idx(idx + 1);
        }
    }

    fn next_screen(&mut self) {
        self.screen = match self.screen {
            Screen::Backend => Screen::Voice,
            Screen::Voice => Screen::Language,
            Screen::Language => Screen::SttModel,
            Screen::SttModel => Screen::Volume,
            Screen::Volume => Screen::Test,
            Screen::Test => Screen::Backend,
        };
    }

    fn prev_screen(&mut self) {
        self.screen = match self.screen {
            Screen::Backend => Screen::Test,
            Screen::Voice => Screen::Backend,
            Screen::Language => Screen::Voice,
            Screen::SttModel => Screen::Language,
            Screen::Volume => Screen::SttModel,
            Screen::Test => Screen::Volume,
        };
    }

    fn start_test_speak(&mut self) {
        if self.running.is_some() {
            return;
        }
        let backend_name = self.selected_backend().to_string();
        let lang = self.selected_lang().to_string();
        let voice = self.selected_voice().map(String::from);
        let qwen_model = self.selected_qwen_model().map(String::from);
        let volume = self.selected_volume();
        let text = match lang.as_str() {
            "fr" => "Bonjour, ceci est un test de synthese vocale.",
            "es" => "Hola, esta es una prueba de sintesis de voz.",
            "de" => "Hallo, dies ist ein Test der Sprachsynthese.",
            "ja" => "こんにちは、これは音声合成のテストです。",
            "zh" => "你好，这是语音合成测试。",
            _ => "Hello, this is a voice synthesis test.",
        };

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                self.status = format!("Error: cannot locate vox binary: {e}");
                self.status_kind = StatusKind::Error;
                return;
            }
        };

        let mut cmd = Command::new(exe);
        cmd.args(["-b", &backend_name, "-l", &lang, "--volume"])
            .arg(format!("{volume:.2}"));
        if let Some(ref v) = voice {
            cmd.args(["-v", v]);
        }
        if let Some(ref m) = qwen_model {
            cmd.args(["-m", m]);
        }
        cmd.arg(text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.status = format!("Error starting test: {e}");
                self.status_kind = StatusKind::Error;
                return;
            }
        };

        let (tx, rx) = mpsc::channel::<String>();
        if let Some(mut stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut buf = [0u8; 512];
                let mut acc = String::new();
                while let Ok(n) = stderr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    for ch in chunk.chars() {
                        if ch == '\n' || ch == '\r' {
                            let clean = strip_ansi(acc.trim());
                            if !clean.is_empty() {
                                let _ = tx.send(clean);
                            }
                            acc.clear();
                        } else {
                            acc.push(ch);
                        }
                    }
                }
                let tail = strip_ansi(acc.trim());
                if !tail.is_empty() {
                    let _ = tx.send(tail);
                }
            });
        }

        self.status = format!("Downloading / speaking with {backend_name}...");
        self.status_kind = StatusKind::Info;
        self.running = Some(RunningTask {
            backend: backend_name,
            child,
            rx,
            started: Instant::now(),
            tick: 0,
            logs: vec!["Initializing backend...".into()],
            progress: None,
        });
    }

    fn poll_running(&mut self) {
        let Some(task) = self.running.as_mut() else {
            return;
        };
        task.tick = task.tick.wrapping_add(1);
        while let Ok(line) = task.rx.try_recv() {
            if let Some(pct) = extract_percent(&line) {
                task.progress = Some(pct);
            }
            if task.logs.last().map(|s| s.as_str()) != Some(line.as_str()) {
                task.logs.push(line);
                if task.logs.len() > 6 {
                    task.logs.remove(0);
                }
            }
        }
        if let Ok(Some(exit)) = task.child.try_wait() {
            while let Ok(line) = task.rx.try_recv() {
                task.logs.push(line);
            }
            let last_msg = task.logs.last().cloned().unwrap_or_default();
            if exit.success() {
                self.status = format!("✓ Test complete ({}).", task.backend);
                self.status_kind = StatusKind::Success;
            } else if !last_msg.is_empty() {
                self.status = format!("✗ {last_msg}");
                self.status_kind = StatusKind::Error;
            } else {
                self.status = format!("✗ Test failed ({exit}).");
                self.status_kind = StatusKind::Error;
            }
            self.running = None;
        }
    }

    fn cancel_running(&mut self) {
        if let Some(mut task) = self.running.take() {
            let _ = task.child.kill();
            let _ = task.child.wait();
            self.status = format!("Cancelled ({}).", task.backend);
            self.status_kind = StatusKind::Info;
        }
    }

    fn save(&mut self) -> Result<()> {
        let conn = db::open()?;
        db::set_preference(&conn, "backend", self.selected_backend())?;
        db::set_preference(&conn, "lang", self.selected_lang())?;
        db::set_preference(&conn, "stt_model", self.selected_stt_model())?;
        if let Some(v) = self.selected_voice() {
            db::set_preference(&conn, "voice", v)?;
        }
        if let Some(m) = self.selected_qwen_model() {
            db::set_preference(&conn, "model", m)?;
        }
        self.status = format!(
            "✓ Saved (backend={}, lang={}, stt={}).",
            self.selected_backend(),
            self.selected_lang(),
            self.selected_stt_model()
                .rsplit('/')
                .next()
                .unwrap_or(self.selected_stt_model())
        );
        self.status_kind = StatusKind::Success;
        Ok(())
    }
}

fn render_scrollable_list(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    items: &[&str],
    selected: usize,
    active: bool,
) {
    let count = if items.is_empty() {
        String::new()
    } else {
        format!(" {}/{} ", selected + 1, items.len())
    };

    let list_items: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            if i == selected && active {
                ListItem::new(format!(" ▸ {item}")).style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else if i == selected {
                ListItem::new(format!(" ▸ {item}")).style(
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                ListItem::new(format!("   {item}")).style(Style::default().fg(Color::Gray))
            }
        })
        .collect();

    let border_style = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = if active {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(Span::styled(format!(" {title} "), title_style))
        .title_bottom(
            Line::from(Span::styled(count, Style::default().fg(Color::DarkGray))).right_aligned(),
        );

    let list = List::new(list_items).block(block);
    let mut state = ListState::default();
    if !items.is_empty() {
        state.select(Some(selected.min(items.len() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw(frame: &mut Frame, app: &App) {
    let outer = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(10),
        Constraint::Length(3),
    ])
    .split(frame.area());

    // --- Header bar ---
    let (accel_label, accel_color) = match Acceleration::current() {
        Acceleration::Metal => (" ⚡ Metal GPU ", Color::Green),
        Acceleration::Cuda => (" ⚡ CUDA GPU ", Color::Green),
        Acceleration::Cpu => (" 🖥 CPU ", Color::Yellow),
    };
    let header_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let header_inner = header_block.inner(outer[0]);
    frame.render_widget(header_block, outer[0]);

    let header_cols = Layout::horizontal([
        Constraint::Min(20),
        Constraint::Length(accel_label.chars().count() as u16 + 2),
    ])
    .split(header_inner);

    let header_left = Line::from(vec![
        Span::styled(
            " vox setup ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("v{}  ", env!("CARGO_PKG_VERSION")),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled("Voice & Model Studio", Style::default().fg(Color::Gray)),
    ]);
    frame.render_widget(Paragraph::new(header_left), header_cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            accel_label,
            Style::default()
                .fg(Color::Black)
                .bg(accel_color)
                .add_modifier(Modifier::BOLD),
        )))
        .right_aligned(),
        header_cols[1],
    );

    // --- Main 2-pane body (Left selectors 58% | Right inspector 42%) ---
    let body = Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(outer[1]);

    // Left pane: top row (Backend + Voice), bottom row (Language + Style + Volume)
    let left_rows =
        Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)]).split(body[0]);

    let top_cols = Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(left_rows[0]);

    let backend_items: Vec<&str> = app.backends.to_vec();
    render_scrollable_list(
        frame,
        top_cols[0],
        "1 Backend",
        &backend_items,
        app.backend_idx,
        app.screen == Screen::Backend,
    );

    let voice_title = if app.selected_backend() == "qwen-native" {
        "2 Model / Clone"
    } else {
        "2 Voice"
    };
    let voice_items: Vec<&str> = app.voices.iter().map(|s| s.as_str()).collect();
    render_scrollable_list(
        frame,
        top_cols[1],
        voice_title,
        &voice_items,
        app.voice_idx,
        app.screen == Screen::Voice,
    );

    let bot_cols = Layout::horizontal([
        Constraint::Percentage(22),
        Constraint::Percentage(54),
        Constraint::Percentage(24),
    ])
    .split(left_rows[1]);

    render_scrollable_list(
        frame,
        bot_cols[0],
        "3 Lang",
        &app.languages,
        app.lang_idx,
        app.screen == Screen::Language,
    );

    render_scrollable_list(
        frame,
        bot_cols[1],
        "4 STT (Whisper)",
        &app.stt_models,
        app.stt_idx,
        app.screen == Screen::SttModel,
    );

    render_scrollable_list(
        frame,
        bot_cols[2],
        "5 Volume",
        VOLUME_PRESETS,
        app.volume_idx,
        app.screen == Screen::Volume,
    );

    // --- Right pane: Model Profile card + Active Config / Actions card ---
    let right_rows =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).split(body[1]);

    let meta = backend_meta(app.selected_backend());
    let profile_lines = vec![
        Line::from(vec![
            Span::styled(
                meta.name,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {}", meta.size), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(Span::styled(meta.tagline, Style::default().fg(Color::Gray))),
        Line::from(""),
        star_line("Speed    ", meta.speed, None),
        star_line("Quality  ", meta.quality, None),
        star_line("CPU      ", meta.cpu, None),
        star_line("GPU      ", meta.gpu, Some(meta.gpu_note)),
        Line::from(""),
        Line::from(vec![
            Span::styled("Scope    ", Style::default().fg(Color::DarkGray)),
            Span::styled(meta.langs, Style::default().fg(Color::White)),
        ]),
    ];

    frame.render_widget(
        Paragraph::new(profile_lines)
            .wrap(Wrap { trim: true })
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .title(Span::styled(
                        " Model Profile ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .border_style(Style::default().fg(Color::DarkGray)),
            ),
        right_rows[0],
    );

    let active_test = app.screen == Screen::Test;
    let cfg_border = if active_test {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let active_entry = app
        .selected_qwen_model()
        .or_else(|| app.selected_voice())
        .unwrap_or("(default)");
    let summary_lines = vec![
        Line::from(vec![
            Span::styled("Backend  ", Style::default().fg(Color::DarkGray)),
            Span::styled(app.selected_backend(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("Voice    ", Style::default().fg(Color::DarkGray)),
            Span::styled(active_entry, Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("STT      ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                app.selected_stt_model()
                    .rsplit('/')
                    .next()
                    .unwrap_or(app.selected_stt_model()),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::from(vec![
            Span::styled("Lang     ", Style::default().fg(Color::DarkGray)),
            Span::styled(app.selected_lang(), Style::default().fg(Color::White)),
            Span::styled("   Vol ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}x", VOLUME_PRESETS[app.volume_idx]),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " T Test ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                " S Save ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                " Q Quit ",
                Style::default().fg(Color::White).bg(Color::DarkGray),
            ),
        ]),
    ];

    frame.render_widget(
        Paragraph::new(summary_lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .padding(Padding::horizontal(1))
                .title(Span::styled(
                    " 6 Preview & Save ",
                    if active_test {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ))
                .border_style(cfg_border),
        ),
        right_rows[1],
    );

    // --- Footer status + keybinds ---
    let status_color = match app.status_kind {
        StatusKind::Info => Color::Gray,
        StatusKind::Success => Color::Green,
        StatusKind::Error => Color::Red,
    };
    let footer_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title_bottom(
            Line::from(Span::styled(
                " ↑↓/jk move · Tab/hl panel · 1-6 jump · T test · S save · Q quit ",
                Style::default().fg(Color::DarkGray),
            ))
            .right_aligned(),
        );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", app.status),
            Style::default().fg(status_color),
        )))
        .block(footer_block),
        outer[2],
    );

    // --- Centered in-TUI download / synthesis modal ---
    if let Some(ref task) = app.running {
        let area = centered_rect(68, 12, frame.area());
        frame.render_widget(Clear, area);

        let spinner = SPINNER[task.tick % SPINNER.len()];
        let elapsed = task.started.elapsed().as_secs_f32();
        let title = format!(
            " {spinner} {} ({elapsed:.1}s) — Esc to cancel ",
            task.backend
        );
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

        let (pct, label) = match task.progress {
            Some(p) => (p, format!("{p}%")),
            None => {
                let p = ((task.tick * 4) % 100) as u16;
                (p, "Downloading / synthesizing...".to_string())
            }
        };
        let gauge = Gauge::default()
            .gauge_style(Style::default().fg(Color::Cyan).bg(Color::DarkGray))
            .percent(pct)
            .label(label);
        frame.render_widget(gauge, rows[0]);

        let log_lines: Vec<Line> = task
            .logs
            .iter()
            .map(|l| Line::from(Span::styled(l.as_str(), Style::default().fg(Color::Gray))))
            .collect();
        frame.render_widget(Paragraph::new(log_lines).wrap(Wrap { trim: true }), rows[2]);
    }
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let h = height.min(area.height);
    let y = area.y + area.height.saturating_sub(h) / 2;
    let w = (area.width * percent_x / 100).max(34).min(area.width);
    let x = area.x + area.width.saturating_sub(w) / 2;
    Rect::new(x, y, w, h)
}

pub fn run() -> Result<()> {
    let mut app = App::new()?;

    terminal::enable_raw_mode().context("failed to enable raw mode")?;
    io::stdout()
        .execute(EnterAlternateScreen)
        .context("failed to enter alternate screen")?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("failed to create terminal")?;

    let result = run_loop(&mut terminal, &mut app);

    terminal::disable_raw_mode().ok();
    io::stdout().execute(LeaveAlternateScreen).ok();

    result
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    loop {
        app.poll_running();
        terminal.draw(|f| draw(f, app))?;

        let timeout = if app.running.is_some() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(250)
        };

        if event::poll(timeout)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if app.running.is_some() {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                    app.cancel_running();
                }
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => {
                    app.should_quit = true;
                }
                KeyCode::Up | KeyCode::Char('k') => app.move_up(),
                KeyCode::Down | KeyCode::Char('j') => app.move_down(),
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.next_screen(),
                KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.prev_screen(),
                KeyCode::Char('1') => app.screen = Screen::Backend,
                KeyCode::Char('2') => app.screen = Screen::Voice,
                KeyCode::Char('3') => app.screen = Screen::Language,
                KeyCode::Char('4') => app.screen = Screen::SttModel,
                KeyCode::Char('5') => app.screen = Screen::Volume,
                KeyCode::Char('6') => app.screen = Screen::Test,
                KeyCode::Char('t') | KeyCode::Enter if app.screen == Screen::Test => {
                    app.start_test_speak();
                }
                KeyCode::Char('t') => app.start_test_speak(),
                KeyCode::Char('s') => {
                    if let Err(e) = app.save() {
                        app.status = format!("✗ Save error: {e}");
                        app.status_kind = StatusKind::Error;
                    }
                }
                KeyCode::Enter => app.next_screen(),
                _ => {}
            }
        }

        if app.should_quit {
            app.cancel_running();
            return Ok(());
        }
    }
}
