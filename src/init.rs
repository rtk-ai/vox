//! Auto-configuration for 24 AI coding agents (all 18 agents supported by
//! `rtk-ai/rtk` plus Claude Desktop, Zed, Amazon Q, Roo Code, and Amp).
//!
//! `vox init` supports:
//! - Interactive guided checkbox menu in a terminal (auto-detects installed agents)
//! - Direct targeting via `--agent <id>` (e.g. `--agent claude`, `--agent cursor`)
//! - Status inspection via `--show`
//! - Clean removal via `--uninstall`
//! - Non-interactive auto-configuration (`--yes` or non-TTY / CI)
//!
//! All file writes are atomic (write temp file + rename) and idempotent.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{ExecutableCommand, cursor};
use serde_json::Value;

const VOX_START: &str = "<!-- vox:start -->";
const VOX_END: &str = "<!-- vox:end -->";

/// What a user types in a Claude Code session to get the vox plugin
/// (`plugins/vox`, listed by `.claude-plugin/marketplace.json`).
pub const PLUGIN_INSTALL_COMMANDS: [&str; 2] = [
    "/plugin marketplace add rtk-ai/vox",
    "/plugin install vox@vox",
];

/// Tells the agent that the Claude Code plugin exists and how the user gets
/// it. An agent cannot discover a plugin that is not installed, so every text
/// vox hands to an agent carries this.
pub fn plugin_note() -> String {
    let [add, install] = PLUGIN_INSTALL_COMMANDS;
    format!(
        "vox has a Claude Code plugin that shows a live voice visualizer above the prompt \
         while it speaks. If the user asks about it, tell them to type `{add}` and then \
         `{install}` (Claude Code 2.1.287 or later)."
    )
}

pub struct InitResult {
    pub claude_md_written: bool,
    pub settings_written: bool,
}

/// The full markdown block written into a fresh CLAUDE.md.
///
/// `lang` is the resolved language. When it is `None` we do not pass `-l` and
/// ask the agent to follow the user's own language instead of forcing one.
pub fn claude_md_block(lang: Option<&str>) -> String {
    let (command, guideline) = speak_example(lang);
    let plugin = plugin_note();
    format!(
        r#"{VOX_START}
## Voice feedback (vox)

This project uses [vox](https://github.com/rtk-ai/vox) for spoken feedback.

After completing a significant task (feature, bug fix, refactor), provide an oral summary:

```bash
{command}
```

Keep summaries under 2 sentences. {guideline}
Do not speak for trivial operations (formatting, single-line fixes).

{plugin}
{VOX_END}"#
    )
}

/// Returns a short block to append to an existing CLAUDE.md.
pub fn claude_md_append_block(lang: Option<&str>) -> String {
    let (command, guideline) = speak_example(lang);
    let plugin = plugin_note();
    format!(
        r#"{VOX_START}
After completing a significant task, call `{command}` to give a spoken summary. {guideline}
{plugin}
{VOX_END}"#
    )
}

/// The example `vox` invocation and the language guideline for a given language.
fn speak_example(lang: Option<&str>) -> (String, String) {
    match lang.and_then(|code| crate::lang::lang_name(code).map(|name| (code, name))) {
        Some((code, name)) => (
            format!(r#"vox -l {code} "Short summary of what was done, in {name}""#),
            format!("Speak {name}."),
        ),
        None => (
            r#"vox "Short summary of what was done""#.to_string(),
            "Match the language the user is writing in.".to_string(),
        ),
    }
}

/// Checks whether the CLAUDE.md content already contains vox markers.
pub fn claude_md_has_vox(content: &str) -> bool {
    content.contains(VOX_START)
}

/// Checks whether a parsed settings.json already has a vox hook.
pub fn has_vox_hook(settings: &Value) -> bool {
    if let Some(hooks) = settings.get("hooks")
        && let Some(stop) = hooks.get("Stop")
        && let Some(arr) = stop.as_array()
    {
        for entry in arr {
            if let Some(inner_hooks) = entry.get("hooks")
                && let Some(inner_arr) = inner_hooks.as_array()
            {
                for h in inner_arr {
                    if let Some(cmd) = h.get("command").and_then(|c| c.as_str())
                        && cmd.starts_with("vox ")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// The Stop-hook command line: a short "done" phrase in the resolved language.
pub fn stop_hook_command(lang: Option<&str>) -> String {
    let phrase = crate::lang::done_phrase(lang);
    match lang {
        Some(code) => format!(r#"vox -l {code} "{phrase}""#),
        None => format!(r#"vox "{phrase}""#),
    }
}

/// Builds the settings.json content, merging with existing content if provided.
pub fn build_settings(existing: Option<&str>, lang: Option<&str>) -> Result<String> {
    let vox_hook = serde_json::json!({
        "hooks": {
            "Stop": [
                {
                    "matcher": "",
                    "hooks": [
                        { "type": "command", "command": stop_hook_command(lang) }
                    ]
                }
            ]
        }
    });

    let merged = match existing {
        Some(content) => {
            let mut base: Value =
                serde_json::from_str(content).context("Invalid JSON in settings.json")?;

            if has_vox_hook(&base) {
                return serde_json::to_string_pretty(&base).context("Failed to serialize settings");
            }

            // Merge hooks
            if let Some(new_hooks) = vox_hook.get("hooks")
                && let Some(new_stop) = new_hooks.get("Stop")
            {
                let base_obj = base
                    .as_object_mut()
                    .context("settings.json is not an object")?;
                let hooks_obj = base_obj
                    .entry("hooks")
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                let hooks_map = hooks_obj
                    .as_object_mut()
                    .context("hooks is not an object")?;

                let stop_arr = hooks_map
                    .entry("Stop")
                    .or_insert_with(|| Value::Array(vec![]));
                if let Some(arr) = stop_arr.as_array_mut()
                    && let Some(new_entries) = new_stop.as_array()
                {
                    arr.extend(new_entries.clone());
                }
            }

            base
        }
        None => vox_hook,
    };

    serde_json::to_string_pretty(&merged).context("Failed to serialize settings")
}

/// Orchestrates the full init: writes CLAUDE.md and .claude/settings.json.
pub fn run_init(project_dir: &Path, lang: Option<&str>) -> Result<InitResult> {
    let mut result = InitResult {
        claude_md_written: false,
        settings_written: false,
    };

    // --- CLAUDE.md ---
    let claude_md_path = project_dir.join("CLAUDE.md");
    if claude_md_path.exists() {
        let content = fs::read_to_string(&claude_md_path).context("Failed to read CLAUDE.md")?;
        if !claude_md_has_vox(&content) {
            let new_content = format!(
                "{}\n\n{}\n",
                content.trim_end(),
                claude_md_append_block(lang)
            );
            atomic_write(&claude_md_path, &new_content).context("Failed to write CLAUDE.md")?;
            result.claude_md_written = true;
        }
    } else {
        atomic_write(&claude_md_path, &format!("{}\n", claude_md_block(lang)))
            .context("Failed to create CLAUDE.md")?;
        result.claude_md_written = true;
    }

    // --- .claude/settings.json ---
    let claude_dir = project_dir.join(".claude");
    let settings_path = claude_dir.join("settings.json");

    if settings_path.exists() {
        let content = fs::read_to_string(&settings_path).context("Failed to read settings.json")?;
        let parsed: Value =
            serde_json::from_str(&content).context("Invalid JSON in settings.json")?;

        if !has_vox_hook(&parsed) {
            let new_content = build_settings(Some(&content), lang)?;
            atomic_write(&settings_path, &format!("{new_content}\n"))
                .context("Failed to write settings.json")?;
            result.settings_written = true;
        }
    } else {
        fs::create_dir_all(&claude_dir).context("Failed to create .claude directory")?;
        let content = build_settings(None, lang)?;
        atomic_write(&settings_path, &format!("{content}\n"))
            .context("Failed to create settings.json")?;
        result.settings_written = true;
    }

    Ok(result)
}

const CONFIGURED: &str = "configured";
const ALREADY_CONFIGURED: &str = "already configured";
const NOT_INSTALLED: &str = "not installed, skipped";
const REMOVED: &str = "removed";
const NOT_CONFIGURED: &str = "not configured";

/// Atomic write via sibling temp file + rename (safe across crashes on POSIX and Windows).
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.vox-tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, content)
        .with_context(|| format!("cannot write temp file {}", tmp_path.display()))?;

    #[cfg(target_os = "windows")]
    if path.exists() {
        let _ = fs::remove_file(path);
    }

    fs::rename(&tmp_path, path)
        .with_context(|| format!("cannot move {} into {}", tmp_path.display(), path.display()))?;
    Ok(())
}

/// Strip a leading UTF-8 BOM if present (common on Windows editors and Trae).
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// How a tool's configuration file names its MCP servers.
#[derive(Clone, Copy)]
enum McpFormat {
    /// A JSON object under this top-level key: `mcpServers` for most tools,
    /// `servers` for VS Code, `mcp` for OpenCode.
    Json(&'static str),
    /// Zed `settings.json` (`context_servers`).
    Zed,
    /// TOML `[mcp_servers.vox]` (Codex CLI, Mistral Vibe).
    Toml,
}

/// One AI tool `vox init` can register the MCP server with.
pub struct McpTarget {
    /// Stable CLI identifier used by `vox init --agent <id>`.
    pub id: &'static str,
    pub label: &'static str,
    /// The file the server entry goes into.
    pub config: PathBuf,
    /// A directory the tool makes for itself. vox never creates it unless the
    /// user explicitly picked this agent: it is how an installed tool is told
    /// from one that is not.
    pub data_dir: PathBuf,
    format: McpFormat,
}

impl McpTarget {
    fn in_dir(
        id: &'static str,
        label: &'static str,
        data_dir: PathBuf,
        file: &str,
        format: McpFormat,
    ) -> Self {
        Self {
            id,
            label,
            config: data_dir.join(file),
            data_dir,
            format,
        }
    }

    /// Whether the tool is on this machine: its configuration file is there,
    /// or the directory it keeps its own data in.
    pub fn is_installed(&self) -> bool {
        self.config.is_file() || self.data_dir.is_dir()
    }

    /// Whether `vox` is already registered in this tool's configuration file.
    pub fn is_configured(&self) -> bool {
        let Ok(raw) = fs::read_to_string(&self.config) else {
            return false;
        };
        let content = strip_bom(&raw);
        match self.format {
            McpFormat::Json(key) => serde_json::from_str::<Value>(content)
                .ok()
                .and_then(|v| v.get(key)?.get("vox").cloned())
                .is_some(),
            McpFormat::Zed => serde_json::from_str::<Value>(content)
                .ok()
                .and_then(|v| v.get("context_servers")?.get("vox").cloned())
                .is_some(),
            McpFormat::Toml => content.contains("[mcp_servers.vox]"),
        }
    }
}

/// What `vox init` did for one tool.
pub struct McpReport {
    pub id: &'static str,
    pub label: &'static str,
    /// As printed: configured, already configured, not installed, removed, or error.
    pub status: String,
    pub installed: bool,
    /// The entry was written by this run, so the tool has to be restarted.
    pub newly_configured: bool,
}

/// Where desktop applications keep their settings on this platform: the
/// parent of Claude Desktop's and VS Code's directories.
pub fn app_config_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Application Support")
    }
    #[cfg(target_os = "windows")]
    {
        dirs::config_dir().unwrap_or_else(|| home.join("AppData/Roaming"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        home.join(".config")
    }
}

fn env_dir(var: &str, fallback: PathBuf) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback)
}

/// All 24 supported AI coding agents (the full 18-agent `rtk-ai/rtk` roster
/// plus Claude Desktop, Zed, Amazon Q, Roo Code, and Amp).
pub fn mcp_targets(home: &Path, app_config: &Path) -> Vec<McpTarget> {
    let servers = McpFormat::Json("mcpServers");
    let vscode_user = app_config.join("Code/User");
    let extension = |id: &'static str, label: &'static str, ext_id: &str| McpTarget {
        id,
        label,
        config: vscode_user
            .join("globalStorage")
            .join(ext_id)
            .join("settings/cline_mcp_settings.json"),
        data_dir: vscode_user.join("globalStorage").join(ext_id),
        format: servers,
    };

    let claude_dir = env_dir("CLAUDE_CONFIG_DIR", home.join(".claude"));
    let codex_dir = env_dir("CODEX_HOME", home.join(".codex"));
    let copilot_dir = env_dir("COPILOT_HOME", home.join(".copilot"));
    let hermes_dir = env_dir("HERMES_HOME", home.join(".hermes"));

    vec![
        // --- Core CLI & IDE agents ---
        McpTarget {
            id: "claude",
            label: "Claude Code",
            config: home.join(".claude.json"),
            data_dir: claude_dir,
            format: servers,
        },
        McpTarget::in_dir(
            "claude-desktop",
            "Claude Desktop",
            app_config.join("Claude"),
            "claude_desktop_config.json",
            servers,
        ),
        McpTarget::in_dir(
            "cursor",
            "Cursor",
            home.join(".cursor"),
            "mcp.json",
            servers,
        ),
        McpTarget::in_dir(
            "windsurf",
            "Windsurf",
            home.join(".codeium/windsurf"),
            "mcp_config.json",
            servers,
        ),
        McpTarget::in_dir(
            "vscode",
            "VS Code / Copilot",
            vscode_user.clone(),
            "mcp.json",
            McpFormat::Json("servers"),
        ),
        McpTarget::in_dir(
            "copilot-cli",
            "GitHub Copilot CLI",
            copilot_dir,
            "mcp-config.json",
            servers,
        ),
        McpTarget::in_dir(
            "zed",
            "Zed",
            home.join(".config/zed"),
            "settings.json",
            McpFormat::Zed,
        ),
        McpTarget::in_dir("codex", "Codex", codex_dir, "config.toml", McpFormat::Toml),
        McpTarget::in_dir(
            "opencode",
            "OpenCode",
            home.join(".config/opencode"),
            "opencode.json",
            McpFormat::Json("mcp"),
        ),
        McpTarget::in_dir(
            "gemini",
            "Gemini",
            home.join(".gemini"),
            "settings.json",
            servers,
        ),
        McpTarget::in_dir(
            "antigravity",
            "Google Antigravity",
            home.join(".gemini/antigravity"),
            "mcp_config.json",
            servers,
        ),
        McpTarget::in_dir("trae", "Trae", home.join(".trae"), "mcp.json", servers),
        McpTarget::in_dir(
            "droid",
            "Factory Droid",
            home.join(".factory"),
            "mcp.json",
            servers,
        ),
        McpTarget::in_dir(
            "vibe",
            "Mistral Vibe",
            home.join(".vibe"),
            "config.toml",
            McpFormat::Toml,
        ),
        McpTarget::in_dir("pi", "Pi", home.join(".pi"), "mcp.json", servers),
        McpTarget::in_dir("omp", "Oh My Pi", home.join(".omp"), "mcp.json", servers),
        McpTarget::in_dir("hermes", "Hermes", hermes_dir, "mcp.json", servers),
        McpTarget::in_dir(
            "openclaw",
            "OpenClaw",
            home.join(".openclaw"),
            "mcp.json",
            servers,
        ),
        McpTarget::in_dir("kimi", "Kimi AI", home.join(".kimi"), "mcp.json", servers),
        McpTarget::in_dir(
            "amazon-q",
            "Amazon Q",
            home.join(".aws/amazonq"),
            "mcp.json",
            servers,
        ),
        extension("cline", "Cline", "saoudrizwan.claude-dev"),
        extension("roo", "Roo Code", "rooveterinaryinc.roo-cline"),
        extension("kilocode", "Kilo Code", "kilocode.kilo-code"),
        McpTarget::in_dir(
            "amp",
            "Amp",
            home.join(".ampcode"),
            "settings.json",
            servers,
        ),
    ]
}

/// All valid `--agent` identifiers, for CLI help and error messages.
pub fn supported_agent_ids() -> Vec<&'static str> {
    let dummy = PathBuf::new();
    mcp_targets(&dummy, &dummy)
        .into_iter()
        .map(|t| t.id)
        .collect()
}

/// Whether `vox init` can show the interactive guided menu (modeled on `rtk init`).
pub fn guided_allowed() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && std::env::var_os("CI").is_none()
}

/// Interactive checkbox menu allowing the user to pick which agents to configure.
/// Detected agents are pre-selected. Returns the list of chosen agent IDs.
pub fn run_guided_agent_menu(targets: &[McpTarget]) -> Result<Vec<&'static str>> {
    let mut selected: Vec<bool> = targets.iter().map(|t| t.is_installed()).collect();
    if !selected.iter().any(|&s| s) && !selected.is_empty() {
        // Default to Claude Code if nothing was detected, just like `rtk init`.
        selected[0] = true;
    }
    let mut cursor_idx: usize = 0;

    terminal::enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();

    let result = (|| -> Result<Vec<&'static str>> {
        loop {
            stdout.execute(Clear(ClearType::All))?;
            stdout.execute(cursor::MoveTo(0, 0))?;

            write!(
                stdout,
                "vox init — Select AI agents to configure (MCP server)\r\n\
                 ↑/↓ or j/k: move   Space: toggle   a: toggle all detected   Enter: confirm   q/Esc: cancel\r\n\r\n"
            )?;

            for (i, target) in targets.iter().enumerate() {
                let pointer = if i == cursor_idx { ">" } else { " " };
                let mark = if selected[i] { "x" } else { " " };
                let tag = if target.is_configured() {
                    " (configured)"
                } else if target.is_installed() {
                    " (detected)"
                } else {
                    ""
                };
                write!(
                    stdout,
                    " {pointer} [{mark}] {:<20} ({}){tag}\r\n",
                    target.label, target.id
                )?;
            }
            stdout.flush()?;

            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        cursor_idx = cursor_idx.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if cursor_idx + 1 < targets.len() {
                            cursor_idx += 1;
                        }
                    }
                    KeyCode::Char(' ') => {
                        selected[cursor_idx] = !selected[cursor_idx];
                    }
                    KeyCode::Char('a') => {
                        let any_unselected = targets
                            .iter()
                            .enumerate()
                            .any(|(i, t)| t.is_installed() && !selected[i]);
                        for (i, t) in targets.iter().enumerate() {
                            if t.is_installed() {
                                selected[i] = any_unselected;
                            }
                        }
                    }
                    KeyCode::Enter => {
                        let chosen: Vec<&'static str> = targets
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| selected[*i])
                            .map(|(_, t)| t.id)
                            .collect();
                        return Ok(chosen);
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        return Ok(Vec::new());
                    }
                    _ => {}
                }
            }
        }
    })();

    let _ = terminal::disable_raw_mode();
    let _ = stdout.execute(Clear(ClearType::All));
    let _ = stdout.execute(cursor::MoveTo(0, 0));
    result
}

/// Register `vox serve` with every tool found under `home`, and report on
/// all supported tools. A tool that is not installed is left alone: writing
/// its file would create the directories of an application that is not there.
pub fn configure_mcp(home: &Path, app_config: &Path, vox_bin: &str) -> Vec<McpReport> {
    configure_mcp_selected(home, app_config, vox_bin, None)
}

/// Register `vox serve` for either all detected tools (`selected = None`) or
/// an explicit list of agent IDs (`selected = Some(&["claude", "cursor"])`).
/// When an agent is explicitly named, its config is written even if its
/// directory did not exist yet.
pub fn configure_mcp_selected(
    home: &Path,
    app_config: &Path,
    vox_bin: &str,
    selected: Option<&[&str]>,
) -> Vec<McpReport> {
    let entry = serde_json::json!({
        "command": vox_bin,
        "args": ["serve"],
        "env": {}
    });

    mcp_targets(home, app_config)
        .into_iter()
        .filter(|target| match selected {
            None => true,
            Some(ids) => ids.contains(&target.id),
        })
        .map(|target| {
            let installed = target.is_installed();
            let should_write = installed || selected.is_some();
            let status = if should_write {
                let written = match target.format {
                    McpFormat::Json(key) => inject_mcp_json(&target.config, key, "vox", &entry),
                    McpFormat::Zed => inject_zed_mcp(&target.config, "vox", vox_bin),
                    McpFormat::Toml => inject_codex_mcp(&target.config, "vox", vox_bin),
                };
                written.unwrap_or_else(|e| format!("error: {e}"))
            } else {
                NOT_INSTALLED.to_string()
            };
            McpReport {
                id: target.id,
                label: target.label,
                installed,
                newly_configured: status == CONFIGURED,
                status,
            }
        })
        .collect()
}

/// Inspect status of all supported tools without modifying any files (`vox init --show`).
pub fn show_mcp_status(home: &Path, app_config: &Path) -> Vec<McpReport> {
    mcp_targets(home, app_config)
        .into_iter()
        .map(|target| {
            let installed = target.is_installed();
            let status = if target.is_configured() {
                CONFIGURED.to_string()
            } else if installed {
                "installed, not configured".to_string()
            } else {
                "not installed".to_string()
            };
            McpReport {
                id: target.id,
                label: target.label,
                installed,
                newly_configured: false,
                status,
            }
        })
        .collect()
}

/// Remove `vox` MCP entries from installed (or explicitly selected) tools (`vox init --uninstall`).
pub fn uninstall_mcp(home: &Path, app_config: &Path, selected: Option<&[&str]>) -> Vec<McpReport> {
    mcp_targets(home, app_config)
        .into_iter()
        .filter(|target| match selected {
            None => true,
            Some(ids) => ids.contains(&target.id),
        })
        .map(|target| {
            let installed = target.is_installed();
            let status = if !target.config.is_file() {
                if installed {
                    NOT_CONFIGURED.to_string()
                } else {
                    NOT_INSTALLED.to_string()
                }
            } else {
                let res = match target.format {
                    McpFormat::Json(key) => remove_mcp_json(&target.config, key, "vox"),
                    McpFormat::Zed => remove_mcp_json(&target.config, "context_servers", "vox"),
                    McpFormat::Toml => remove_toml_mcp(&target.config, "vox"),
                };
                res.unwrap_or_else(|e| format!("error: {e}"))
            };
            McpReport {
                id: target.id,
                label: target.label,
                installed,
                newly_configured: status == REMOVED,
                status,
            }
        })
        .collect()
}

/// Inject an MCP server into a JSON config with a configurable top-level key.
/// Works for: Claude (`mcpServers`), Cursor (`mcpServers`), Windsurf (`mcpServers`),
/// OpenCode (`mcp`), VS Code (`servers`), etc.
pub fn inject_mcp_json(
    config_path: &PathBuf,
    top_key: &str,
    name: &str,
    entry: &Value,
) -> Result<String> {
    let mut config: Value = if config_path.exists() {
        let raw = fs::read_to_string(config_path)
            .with_context(|| format!("cannot read {}", config_path.display()))?;
        serde_json::from_str(strip_bom(&raw))
            .with_context(|| format!("invalid JSON in {}", config_path.display()))?
    } else {
        serde_json::json!({})
    };

    let servers = config
        .as_object_mut()
        .context("config is not a JSON object")?
        .entry(top_key)
        .or_insert_with(|| serde_json::json!({}));

    if let Some(existing) = servers.get(name)
        && existing.get("command").and_then(|v| v.as_str())
            == entry.get("command").and_then(|v| v.as_str())
    {
        return Ok(ALREADY_CONFIGURED.into());
    }

    servers
        .as_object_mut()
        .context("MCP servers field is not a JSON object")?
        .insert(name.to_string(), entry.clone());

    let output = serde_json::to_string_pretty(&config)?;
    atomic_write(config_path, &format!("{output}\n"))
        .with_context(|| format!("cannot write {}", config_path.display()))?;

    Ok(CONFIGURED.into())
}

fn remove_mcp_json(config_path: &Path, top_key: &str, name: &str) -> Result<String> {
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("cannot read {}", config_path.display()))?;
    let mut config: Value = serde_json::from_str(strip_bom(&raw))
        .with_context(|| format!("invalid JSON in {}", config_path.display()))?;

    let removed = config
        .as_object_mut()
        .and_then(|o| o.get_mut(top_key))
        .and_then(|s| s.as_object_mut())
        .and_then(|m| m.remove(name))
        .is_some();

    if !removed {
        return Ok(NOT_CONFIGURED.into());
    }

    let output = serde_json::to_string_pretty(&config)?;
    atomic_write(config_path, &format!("{output}\n"))
        .with_context(|| format!("cannot write {}", config_path.display()))?;
    Ok(REMOVED.into())
}

/// Shorthand for Claude/Cursor/Windsurf style (`mcpServers` key).
pub fn inject_mcp_server(config_path: &PathBuf, name: &str, entry: &Value) -> Result<String> {
    inject_mcp_json(config_path, "mcpServers", name, entry)
}

/// Inject into VS Code / Copilot `.vscode/mcp.json` (uses `servers` key, no `env` wrapper).
pub fn inject_vscode_mcp(config_path: &PathBuf, name: &str, entry: &Value) -> Result<String> {
    inject_mcp_json(config_path, "servers", name, entry)
}

/// Inject into Zed `settings.json` (uses `context_servers` with nested `command` object).
pub fn inject_zed_mcp(config_path: &PathBuf, name: &str, command: &str) -> Result<String> {
    let mut config: Value = if config_path.exists() {
        let raw = fs::read_to_string(config_path)
            .with_context(|| format!("cannot read {}", config_path.display()))?;
        serde_json::from_str(strip_bom(&raw))
            .with_context(|| format!("invalid JSON in {}", config_path.display()))?
    } else {
        serde_json::json!({})
    };

    let servers = config
        .as_object_mut()
        .context("config is not a JSON object")?
        .entry("context_servers")
        .or_insert_with(|| serde_json::json!({}));

    if servers.get(name).is_some() {
        return Ok(ALREADY_CONFIGURED.into());
    }

    let zed_entry = serde_json::json!({
        "command": {
            "path": command,
            "args": ["serve"],
            "env": {}
        },
        "settings": {}
    });

    servers
        .as_object_mut()
        .context("context_servers is not a JSON object")?
        .insert(name.to_string(), zed_entry);

    let output = serde_json::to_string_pretty(&config)?;
    atomic_write(config_path, &format!("{output}\n"))
        .with_context(|| format!("cannot write {}", config_path.display()))?;

    Ok(CONFIGURED.into())
}

/// Inject into TOML config (`[mcp_servers.<name>]`) — Codex CLI and Mistral Vibe.
/// Properly escapes backslashes so Windows paths (`C:\Users\...\vox.exe`) remain valid TOML.
pub fn inject_codex_mcp(config_path: &PathBuf, name: &str, command: &str) -> Result<String> {
    let content = if config_path.exists() {
        let raw = fs::read_to_string(config_path)
            .with_context(|| format!("cannot read {}", config_path.display()))?;
        strip_bom(&raw).to_string()
    } else {
        String::new()
    };

    let section_header = format!("[mcp_servers.{name}]");
    if content.contains(&section_header) {
        return Ok(ALREADY_CONFIGURED.into());
    }

    let escaped_cmd = serde_json::to_string(command)?;
    let toml_block = format!("\n{section_header}\ncommand = {escaped_cmd}\nargs = [\"serve\"]\n");

    let new_content = format!("{}{}", content.trim_end(), toml_block);
    atomic_write(config_path, &format!("{new_content}\n"))
        .with_context(|| format!("cannot write {}", config_path.display()))?;

    Ok(CONFIGURED.into())
}

fn remove_toml_mcp(config_path: &Path, name: &str) -> Result<String> {
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("cannot read {}", config_path.display()))?;
    let content = strip_bom(&raw);
    let section_header = format!("[mcp_servers.{name}]");
    if !content.contains(&section_header) {
        return Ok(NOT_CONFIGURED.into());
    }

    let mut out = Vec::new();
    let mut skipping = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == section_header {
            skipping = true;
            continue;
        }
        if skipping && trimmed.starts_with('[') {
            skipping = false;
        }
        if !skipping {
            out.push(line);
        }
    }

    let new_content = format!("{}\n", out.join("\n").trim_end());
    atomic_write(config_path, &new_content)
        .with_context(|| format!("cannot write {}", config_path.display()))?;
    Ok(REMOVED.into())
}

/// Inject into OpenCode `opencode.json` (uses `mcp` key with `command`+`args`).
pub fn inject_opencode_mcp(config_path: &PathBuf, name: &str, entry: &Value) -> Result<String> {
    inject_mcp_json(config_path, "mcp", name, entry)
}
