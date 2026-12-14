//! Agent/terminal presets shown in the terminal card header.
//!
//! Defaults are intentionally command-line only; `agents.toml` in
//! `<vault>/.low-multi-space/` overrides them.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreset {
    pub name: String,
    pub command: String,
}

impl AgentPreset {
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
        }
    }

    pub fn defaults() -> Vec<Self> {
        let custom = if cfg!(windows) {
            "pwsh -NoLogo"
        } else {
            "sh"
        };
        vec![
            Self::new("Default Shell", ""),
            Self::new("Claude Code", "claude"),
            Self::new("Aider", "aider"),
            Self::new("Ollama", "ollama run llama3"),
            Self::new("Custom Command", custom),
        ]
    }

    /// Human label for an empty command (PTY shell detection).
    pub fn display_command(&self) -> &str {
        if self.command.trim().is_empty() {
            "Default shell"
        } else {
            &self.command
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_presets_match_the_checklist() {
        let presets = AgentPreset::defaults();
        let names: Vec<&str> = presets.iter().map(|preset| preset.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Default Shell",
                "Claude Code",
                "Aider",
                "Ollama",
                "Custom Command"
            ]
        );
        assert_eq!(presets[0].display_command(), "Default shell");
        assert_eq!(presets[1].command, "claude");
        assert!(!presets[4].command.is_empty());
    }
}
