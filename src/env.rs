//! Environment variables and process facts that describe the terminal.

/// Variables whose value is safe and useful to report verbatim.
const SHOWN: &[&str] = &[
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "TERMINAL_EMULATOR",
    "VTE_VERSION",
    "KONSOLE_VERSION",
    "WT_SESSION",
    "KITTY_WINDOW_ID",
    "WEZTERM_EXECUTABLE",
    "GHOSTTY_RESOURCES_DIR",
    "ALACRITTY_LOG",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "COLUMNS",
    "LINES",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "TERMINFO",
    "SHELL",
];

/// Variables that may carry addresses or paths; only their presence is reported.
const PRESENCE_ONLY: &[&str] = &[
    "TMUX",
    "STY",
    "ZELLIJ",
    "SSH_TTY",
    "SSH_CONNECTION",
    "ITERM_SESSION_ID",
    "WEZTERM_PANE",
    "KITTY_PID",
    "ALACRITTY_SOCKET",
];

/// A reported environment variable.
#[derive(Debug, Clone)]
pub struct EnvVar {
    pub name: &'static str,
    /// `None` when unset; for presence-only variables, `Some("(set)")`.
    pub value: Option<String>,
}

/// Collected environment facts.
#[derive(Debug, Clone)]
pub struct EnvInfo {
    pub vars: Vec<EnvVar>,
    pub os: &'static str,
    pub arch: &'static str,
}

impl EnvInfo {
    pub fn collect() -> Self {
        let mut vars = Vec::new();
        for &name in SHOWN {
            vars.push(EnvVar {
                name,
                value: std::env::var(name).ok(),
            });
        }
        for &name in PRESENCE_ONLY {
            vars.push(EnvVar {
                name,
                value: std::env::var_os(name).map(|_| String::from("(set)")),
            });
        }
        Self {
            vars,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    /// Value of a collected variable, if set.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|v| v.name == name)
            .and_then(|v| v.value.as_deref())
    }

    /// Name of a terminal multiplexer wrapping this session, if any.
    pub fn multiplexer(&self) -> Option<&'static str> {
        if self.get("TMUX").is_some() {
            Some("tmux")
        } else if self.get("STY").is_some() {
            Some("screen")
        } else if self.get("ZELLIJ").is_some() {
            Some("zellij")
        } else {
            None
        }
    }

    /// Whether the session runs over SSH.
    pub fn over_ssh(&self) -> bool {
        self.get("SSH_TTY").is_some() || self.get("SSH_CONNECTION").is_some()
    }
}
