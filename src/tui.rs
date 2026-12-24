//! Interactive TUI for human users to configure vox.
//!
//! Launched via `vox setup`. Provides a menu to select backend, voice, language,
//! style, and test speech in real-time. AI agents use CLI flags instead.

use std::io::{self, Stdout};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::prelude::*;
use ratatui::widgets::*;

use crate::backend::{self, SpeakOptions};
use crate::config;
use crate::db;

/// All screens in the TUI.
#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Backend,
    Voice,
    Language,
    Style,
    Volume,
    Test,
}

const VOLUME_PRESETS: &[&str] = &["0.5", "0.75", "1.0", "1.25", "1.5", "2.0", "3.0"];

struct BackendMeta {
    name: &'static str,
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

fn star_spans(label: &'static str, rating: u8, note: Option<&'static str>) -> Line<'static> {
    let filled = "★".repeat(rating.min(5) as usize);
    let empty = "☆".repeat(5usize.saturating_sub(rating.min(5) as usize));
    let mut spans = vec![
        Span::styled(label, Style::default().fg(Color::DarkGray)),
        Span::styled(filled, Style::default().fg(Color::Yellow)),
        Span::styled(empty, Style::default().fg(Color::DarkGray)),
    ];
    if let Some(n) = note {
        spans.push(Span::styled(
            format!(" {n}"),
            Style::default().fg(Color::Cyan),
        ));
    }
    Line::from(spans)
}

struct App {
    screen: Screen,
    backends: Vec<&'static str>,
    backend_idx: usize,
    voices: Vec<String>,
    voice_idx: usize,
    languages: Vec<&'static str>,
    lang_idx: usize,
    styles: Vec<&'static str>,
    style_idx: usize,
    volume_idx: usize,
    status: String,
    should_quit: bool,
}

impl App {
    fn new() -> Result<Self> {
        let conn = db::open()?;
        let prefs = db::get_preferences(&conn)?;

        // Every backend this build can run, the defaults first.
        #[allow(unused_mut)]
        let mut backends = vec!["pocket", "piper", "qwen-native"];
        #[cfg(feature = "kokoro")]
        backends.push("kokoro");
        #[cfg(target_os = "macos")]
        backends.push("say");

        let current_backend = prefs.backend.as_deref().unwrap_or(config::DEFAULT_BACKEND);
        let backend_idx = backends
            .iter()
            .position(|b| b.split_whitespace().next() == Some(current_backend))
            .unwrap_or(0);

        let languages: Vec<&str> = config::SUPPORTED_LANGS.to_vec();
        let lang_idx = prefs
            .lang
            .as_deref()
            .and_then(|l| languages.iter().position(|x| *x == l))
            .unwrap_or(0);

        let styles = vec![
            "(default)",
            "calm",
            "energetic",
            "warm",
            "authoritative",
            "cheerful",
            "serious",
        ];
        let style_idx = prefs
            .style
            .as_deref()
            .and_then(|s| styles.iter().position(|x| *x == s))
            .unwrap_or(0);

        // The name is the first word of the label.
        let voices = Self::load_voices(
            backends[backend_idx]
                .split_whitespace()
                .next()
                .unwrap_or(config::DEFAULT_BACKEND),
        );

        let voice_idx = prefs
            .voice
            .as_deref()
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
            styles,
            style_idx,
            volume_idx,
            status: "Arrow keys to navigate, Enter to select, Tab to switch section, T to test, S to save, Q to quit".into(),
            should_quit: false,
        })
    }

    fn load_voices(backend_name: &str) -> Vec<String> {
        backend::get_backend(backend_name)
            .and_then(|b| b.list_voices())
            .unwrap_or_else(|_| vec!["(default)".into()])
    }

    fn selected_backend(&self) -> &str {
        // Extract backend name (first word before spaces)
        self.backends[self.backend_idx]
            .split_whitespace()
            .next()
            .unwrap_or("say")
    }

    fn selected_lang(&self) -> &str {
        self.languages[self.lang_idx]
    }

    fn selected_voice(&self) -> Option<&str> {
        let v = self.voices.get(self.voice_idx).map(|s| s.as_str())?;
        if v.starts_with('(') { None } else { Some(v) }
    }

    fn selected_style(&self) -> Option<&str> {
        let s = self.styles[self.style_idx];
        if s == "(default)" { None } else { Some(s) }
    }

    fn selected_volume(&self) -> f32 {
        VOLUME_PRESETS[self.volume_idx].parse().unwrap_or(1.0)
    }

    fn current_list_len(&self) -> usize {
        match self.screen {
            Screen::Backend => self.backends.len(),
            Screen::Voice => self.voices.len(),
            Screen::Language => self.languages.len(),
            Screen::Style => self.styles.len(),
            Screen::Volume => VOLUME_PRESETS.len(),
            Screen::Test => 2,
        }
    }

    fn current_idx(&self) -> usize {
        match self.screen {
            Screen::Backend => self.backend_idx,
            Screen::Voice => self.voice_idx,
            Screen::Language => self.lang_idx,
            Screen::Style => self.style_idx,
            Screen::Volume => self.volume_idx,
            Screen::Test => 0,
        }
    }

    fn set_idx(&mut self, idx: usize) {
        match self.screen {
            Screen::Backend => {
                self.backend_idx = idx;
                let name = self.backends[idx]
                    .split_whitespace()
                    .next()
                    .unwrap_or("say");
                self.voices = Self::load_voices(name);
                self.voice_idx = 0;
            }
            Screen::Voice => self.voice_idx = idx,
            Screen::Language => self.lang_idx = idx,
            Screen::Style => self.style_idx = idx,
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
            Screen::Language => Screen::Style,
            Screen::Style => Screen::Volume,
            Screen::Volume => Screen::Test,
            Screen::Test => Screen::Backend,
        };
    }

    fn prev_screen(&mut self) {
        self.screen = match self.screen {
            Screen::Backend => Screen::Test,
            Screen::Voice => Screen::Backend,
            Screen::Language => Screen::Voice,
            Screen::Style => Screen::Language,
            Screen::Volume => Screen::Style,
            Screen::Test => Screen::Volume,
        };
    }

    fn test_speak(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
        let backend_name = self.selected_backend().to_string();
        let lang = self.selected_lang().to_string();
        let voice = self.selected_voice().map(String::from);
        let opts = SpeakOptions {
            voice: voice.clone(),
            lang: Some(lang.clone()),
            style: self.selected_style().map(String::from),
            volume: self.selected_volume(),
            ..Default::default()
        };
        let text = match lang.as_str() {
            "fr" => "Bonjour, ceci est un test de synthese vocale.",
            "es" => "Hola, esta es una prueba de sintesis de voz.",
            "de" => "Hallo, dies ist ein Test der Sprachsynthese.",
            "ja" => "こんにちは、これは音声合成のテストです。",
            "zh" => "你好，这是语音合成测试。",
            _ => "Hello, this is a voice synthesis test.",
        };

        // Suspend the alternate screen & raw mode so model download progress
        // bars (hf-hub / piper / kokoro) and stderr logs render cleanly without
        // corrupting the ratatui frame.
        let _ = terminal::disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
        eprintln!(
            "Testing {backend_name} (lang={lang}, voice={})...",
            voice.as_deref().unwrap_or("default")
        );

        let outcome = match backend::get_backend(&backend_name) {
            Ok(b) => match b.speak(text, &opts) {
                Ok(()) => "Test complete.".into(),
                Err(e) => format!("Error: {e}"),
            },
            Err(e) => format!("Backend error: {e}"),
        };

        // Resume TUI and force a full redraw so no stderr artifacts remain.
        let _ = io::stdout().execute(EnterAlternateScreen);
        let _ = terminal::enable_raw_mode();
        let _ = terminal.clear();

        // Drain any keypresses buffered while downloading/speaking.
        while event::poll(Duration::ZERO).unwrap_or(false) {
            let _ = event::read();
        }

        self.status = outcome;
    }

    fn save(&mut self) -> Result<()> {
        let conn = db::open()?;
        db::set_preference(&conn, "backend", self.selected_backend())?;
        db::set_preference(&conn, "lang", self.selected_lang())?;
        if let Some(v) = self.selected_voice() {
            db::set_preference(&conn, "voice", v)?;
        }
        if let Some(s) = self.selected_style() {
            db::set_preference(&conn, "style", s)?;
        }
        self.status = "Preferences saved.".into();
        Ok(())
    }
}

fn render_list<'a>(title: &'a str, items: &[&str], selected: usize, active: bool) -> List<'a> {
    let items: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let marker = if i == selected { "> " } else { "  " };
            let style = if i == selected && active {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if i == selected {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            ListItem::new(format!("{marker}{item}")).style(style)
        })
        .collect();

    let border_style = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    List::new(items).block(
        Block::bordered()
            .title(format!(" {title} "))
            .border_style(border_style),
    )
}

fn draw(frame: &mut Frame, app: &App) {
    let outer = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(3),
    ])
    .split(frame.area());

    // Title
    frame.render_widget(
        Paragraph::new(" vox setup — interactive voice configuration").style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        outer[0],
    );

    // Main area: 6 columns (wider Config/Ratings panel on the right)
    let cols = Layout::horizontal([
        Constraint::Percentage(15),
        Constraint::Percentage(23),
        Constraint::Percentage(10),
        Constraint::Percentage(14),
        Constraint::Percentage(10),
        Constraint::Percentage(28),
    ])
    .split(outer[1]);

    // Backend list
    let backend_items: Vec<&str> = app.backends.to_vec();
    frame.render_widget(
        render_list(
            "Backend",
            &backend_items,
            app.backend_idx,
            app.screen == Screen::Backend,
        ),
        cols[0],
    );

    // Voice list
    let voice_items: Vec<&str> = app.voices.iter().map(|s| s.as_str()).collect();
    frame.render_widget(
        render_list(
            "Voice",
            &voice_items,
            app.voice_idx,
            app.screen == Screen::Voice,
        ),
        cols[1],
    );

    // Language list
    frame.render_widget(
        render_list(
            "Language",
            &app.languages,
            app.lang_idx,
            app.screen == Screen::Language,
        ),
        cols[2],
    );

    // Style list
    frame.render_widget(
        render_list(
            "Style",
            &app.styles,
            app.style_idx,
            app.screen == Screen::Style,
        ),
        cols[3],
    );

    // Volume list
    let volume_items: Vec<&str> = VOLUME_PRESETS.to_vec();
    frame.render_widget(
        render_list(
            "Volume",
            &volume_items,
            app.volume_idx,
            app.screen == Screen::Volume,
        ),
        cols[4],
    );

    // Summary + backend star ratings + actions
    let meta = backend_meta(app.selected_backend());
    let summary = vec![
        Line::from(vec![
            Span::styled("Backend: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                meta.name,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({})", meta.size),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("Voice:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                app.selected_voice().unwrap_or("(default)"),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled("Lang:    ", Style::default().fg(Color::DarkGray)),
            Span::styled(app.selected_lang(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("Style:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                app.selected_style().unwrap_or("(default)"),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled("Volume:  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}x", VOLUME_PRESETS[app.volume_idx]),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(""),
        star_spans("Speed:   ", meta.speed, None),
        star_spans("Quality: ", meta.quality, None),
        star_spans("CPU:     ", meta.cpu, None),
        star_spans("GPU:     ", meta.gpu, Some(meta.gpu_note)),
        Line::from(vec![
            Span::styled("Scope:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(meta.langs, Style::default().fg(Color::White)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "[T] Test  [S] Save  [Q] Quit",
            Style::default().fg(Color::Green),
        )),
    ];

    let active_test = app.screen == Screen::Test;
    let border_style = if active_test {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    frame.render_widget(
        Paragraph::new(summary).block(
            Block::bordered()
                .title(" Config ")
                .border_style(border_style),
        ),
        cols[5],
    );

    // Status bar
    frame.render_widget(
        Paragraph::new(app.status.as_str()).block(
            Block::bordered()
                .title(" Status ")
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        outer[2],
    );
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
        terminal.draw(|f| draw(f, app))?;

        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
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
                KeyCode::Char('t') | KeyCode::Enter if app.screen == Screen::Test => {
                    app.test_speak(terminal);
                }
                KeyCode::Char('t') => app.test_speak(terminal),
                KeyCode::Char('s') => {
                    if let Err(e) = app.save() {
                        app.status = format!("Save error: {e}");
                    }
                }
                KeyCode::Enter => app.next_screen(),
                _ => {}
            }
        }

        if app.should_quit {
            return Ok(());
        }
    }
}
