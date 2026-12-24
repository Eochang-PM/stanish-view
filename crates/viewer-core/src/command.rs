//! String-ID command registry with MPC-BE default bindings.
//!
//! Every user-facing operation is addressed by a [`CommandId`] string so
//! shortcuts, palettes, and future plugin commands integrate through one
//! registry (docs/08 extensibility point 2).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};

/// Stable string identifier for a command.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CommandId(pub String);

impl CommandId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for CommandId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for CommandId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Registry entry describing one command and its default key binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMeta {
    pub id: CommandId,
    pub label: String,
    pub category: String,
    pub binding: String,
}

impl CommandMeta {
    pub fn new(
        id: CommandId,
        label: impl Into<String>,
        category: impl Into<String>,
        binding: impl Into<String>,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            category: category.into(),
            binding: binding.into(),
        }
    }

    /// Case- and whitespace-insensitive key used for binding lookup.
    pub fn normalized_binding(&self) -> String {
        normalize_binding(&self.binding)
    }
}

fn normalize_binding(binding: &str) -> String {
    binding
        .split('+')
        .map(|part| part.trim().to_lowercase())
        .collect::<Vec<_>>()
        .join("+")
}

/// Ordered command list plus a normalized binding → command index.
///
/// [`Default`] registers the MPC-BE compatible baseline (see
/// [`default_mpc_be_commands`]); user rebinding happens through
/// [`CommandRegistry::set_user_binding`], which frees the old key and
/// rejects bindings owned by another command.
#[derive(Debug, Clone)]
pub struct CommandRegistry {
    commands: Vec<CommandMeta>,
    binding_index: BTreeMap<String, CommandId>,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            binding_index: BTreeMap::new(),
        }
    }

    pub fn commands(&self) -> &[CommandMeta] {
        &self.commands
    }

    pub fn find(&self, id: &CommandId) -> Option<&CommandMeta> {
        self.commands.iter().find(|meta| &meta.id == id)
    }

    /// Resolves a key chord (case-insensitive) to its command.
    pub fn find_by_binding(&self, binding: &str) -> Option<&CommandMeta> {
        let id = self.binding_index.get(&normalize_binding(binding))?;
        self.find(id)
    }

    /// Registers a new command. Rejects empty ids, empty bindings,
    /// duplicate ids, and bindings already owned by another command.
    pub fn register(&mut self, meta: CommandMeta) -> Result<()> {
        if meta.id.is_empty() {
            return Err(MediaError::Config(
                "CommandRegistry: CommandId must not be empty".into(),
            ));
        }
        if meta.binding.trim().is_empty() {
            return Err(MediaError::Config(format!(
                "CommandRegistry: command '{}' has an empty binding",
                meta.id
            )));
        }
        if self.find(&meta.id).is_some() {
            return Err(MediaError::Config(format!(
                "CommandRegistry: duplicate command id '{}'",
                meta.id
            )));
        }
        let key = normalize_binding(&meta.binding);
        if let Some(owner) = self.binding_index.get(&key) {
            return Err(MediaError::Config(format!(
                "CommandRegistry: binding '{}' is already registered to '{}'",
                meta.binding, owner
            )));
        }
        self.binding_index.insert(key, meta.id.clone());
        self.commands.push(meta);
        Ok(())
    }

    /// User overwrite: rebinds an existing command to a new chord.
    /// The previous binding is released; a chord owned by another
    /// command is rejected with the owning command recorded in the
    /// error message.
    pub fn set_user_binding(&mut self, id: &CommandId, new_binding: &str) -> Result<()> {
        if new_binding.trim().is_empty() {
            return Err(MediaError::Config(format!(
                "CommandRegistry: new binding for '{id}' must not be empty"
            )));
        }
        let position = self
            .commands
            .iter()
            .position(|meta| &meta.id == id)
            .ok_or_else(|| {
                MediaError::Config(format!("CommandRegistry: unknown command '{id}'"))
            })?;
        let key = normalize_binding(new_binding);
        if let Some(owner) = self.binding_index.get(&key) {
            if owner != id {
                return Err(MediaError::Config(format!(
                    "CommandRegistry: binding '{new_binding}' is owned by '{owner}'"
                )));
            }
        }
        let old_key = normalize_binding(&self.commands[position].binding);
        if self
            .binding_index
            .get(&old_key)
            .is_some_and(|owner| owner == id)
        {
            self.binding_index.remove(&old_key);
        }
        self.commands[position].binding = new_binding.to_owned();
        self.binding_index.insert(key, id.clone());
        Ok(())
    }
}

impl Default for CommandRegistry {
    fn default() -> Self {
        let mut registry = Self::new();
        for meta in default_mpc_be_commands() {
            // The default table is static and known to be conflict-free;
            // a failure here is a programming error, not user input.
            registry
                .register(meta)
                .expect("default MPC-BE command registration must succeed");
        }
        registry
    }
}

/// MPC-BE compatible baseline bindings (docs: MPC-BE shortcut table).
pub fn default_mpc_be_commands() -> Vec<CommandMeta> {
    vec![
        CommandMeta::new(
            CommandId::new("mpc-be.play_pause"),
            "Play/Pause",
            "playback",
            "Space",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.step_forward"),
            "Step forward one frame",
            "playback",
            "Ctrl+Right",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.step_back"),
            "Step back one frame",
            "playback",
            "Ctrl+Left",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.seek_forward"),
            "Seek forward 5 seconds",
            "playback",
            "Right",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.seek_back"),
            "Seek back 5 seconds",
            "playback",
            "Left",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.speed_up"),
            "Increase playback speed",
            "playback",
            "Ctrl+Up",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.speed_down"),
            "Decrease playback speed",
            "playback",
            "Ctrl+Down",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.speed_reset"),
            "Reset playback speed",
            "playback",
            "Ctrl+R",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.volume_up"),
            "Volume up",
            "volume",
            "Up",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.volume_down"),
            "Volume down",
            "volume",
            "Down",
        ),
        CommandMeta::new(CommandId::new("mpc-be.mute"), "Mute", "volume", "M"),
        CommandMeta::new(
            CommandId::new("mpc-be.fullscreen"),
            "Toggle fullscreen",
            "view",
            "Alt+Enter",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.interpolation_toggle"),
            "Toggle scale interpolation (Smooth/Nearest)",
            "view",
            "N",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.details_panel"),
            "Toggle details panel",
            "view",
            "Tab",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.external_app"),
            "Launch external app",
            "external",
            "E",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.copy_image"),
            "Copy image to clipboard",
            "clipboard",
            "Ctrl+C",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.copy_files"),
            "Copy file paths to clipboard",
            "clipboard",
            "Ctrl+Shift+C",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.pen_tool"),
            "Pen annotation tool",
            "annotation",
            "P",
        ),
        CommandMeta::new(
            CommandId::new("mpc-be.text_tool"),
            "Text annotation tool",
            "annotation",
            "T",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_contains_mpc_be_baseline() {
        let registry = CommandRegistry::default();
        assert_eq!(registry.commands().len(), default_mpc_be_commands().len());
        assert_eq!(registry.commands().len(), 19);

        assert_eq!(
            registry.find_by_binding("Space").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.play_pause"))
        );
        assert_eq!(
            registry.find_by_binding("Ctrl+Right").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.step_forward"))
        );
        assert_eq!(
            registry.find_by_binding("Ctrl+Left").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.step_back"))
        );
        assert_eq!(
            registry.find_by_binding("Right").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.seek_forward"))
        );
        assert_eq!(
            registry.find_by_binding("Left").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.seek_back"))
        );
        assert_eq!(
            registry.find_by_binding("Ctrl+Up").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.speed_up"))
        );
        assert_eq!(
            registry.find_by_binding("Ctrl+Down").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.speed_down"))
        );
        assert_eq!(
            registry.find_by_binding("Ctrl+R").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.speed_reset"))
        );
        assert_eq!(
            registry.find_by_binding("Up").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.volume_up"))
        );
        assert_eq!(
            registry.find_by_binding("Down").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.volume_down"))
        );
        assert_eq!(
            registry.find_by_binding("M").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.mute"))
        );
        assert_eq!(
            registry.find_by_binding("Alt+Enter").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.fullscreen"))
        );
        assert_eq!(
            registry.find_by_binding("N").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.interpolation_toggle"))
        );
        assert_eq!(
            registry.find_by_binding("Tab").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.details_panel"))
        );
        assert_eq!(
            registry.find_by_binding("E").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.external_app"))
        );
        assert_eq!(
            registry
                .find_by_binding("Ctrl+Shift+C")
                .map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.copy_files"))
        );
        assert_eq!(
            registry.find_by_binding("P").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.pen_tool"))
        );
        assert_eq!(
            registry.find_by_binding("T").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.text_tool"))
        );
    }

    #[test]
    fn binding_lookup_is_case_insensitive() {
        let registry = CommandRegistry::default();
        assert_eq!(
            registry.find_by_binding("ctrl+c").map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.copy_image"))
        );
        assert_eq!(
            registry
                .find_by_binding("  ctrl + shift + c  ")
                .map(|m| m.id.clone()),
            Some(CommandId::new("mpc-be.copy_files"))
        );
        assert!(registry.find_by_binding("Ctrl+B").is_none());
    }

    #[test]
    fn user_override_replaces_and_frees_old_binding() {
        let mut registry = CommandRegistry::default();
        let id = CommandId::new("mpc-be.copy_image");
        registry.set_user_binding(&id, "Ctrl+Alt+C").unwrap();

        assert_eq!(
            registry.find_by_binding("Ctrl+Alt+C").map(|m| m.id.clone()),
            Some(id.clone())
        );
        assert!(registry.find_by_binding("Ctrl+C").is_none());
        assert_eq!(
            registry.find(&id).map(|m| m.binding.as_str()),
            Some("Ctrl+Alt+C")
        );
    }

    #[test]
    fn user_override_rejects_conflicts_and_unknown_ids() {
        let mut registry = CommandRegistry::default();

        // Space is owned by play_pause.
        let error = registry
            .set_user_binding(&CommandId::new("mpc-be.text_tool"), "Space")
            .unwrap_err();
        assert!(error.to_string().contains("mpc-be.play_pause"));

        assert!(registry
            .set_user_binding(&CommandId::new("nope"), "X")
            .is_err());
        assert!(registry
            .set_user_binding(&CommandId::new("mpc-be.mute"), "   ")
            .is_err());
    }

    #[test]
    fn register_rejects_duplicates_and_empty_bindings() {
        let mut registry = CommandRegistry::new();
        registry
            .register(CommandMeta::new(
                CommandId::new("demo.one"),
                "One",
                "demo",
                "F1",
            ))
            .unwrap();
        assert!(registry
            .register(CommandMeta::new(
                CommandId::new("demo.one"),
                "Again",
                "demo",
                "F2",
            ))
            .is_err());
        assert!(registry
            .register(CommandMeta::new(
                CommandId::new("demo.two"),
                "Two",
                "demo",
                "F1",
            ))
            .is_err());
        assert!(registry
            .register(CommandMeta::new(
                CommandId::new("demo.three"),
                "Three",
                "demo",
                " ",
            ))
            .is_err());
        assert!(registry
            .register(CommandMeta::new(
                CommandId::new("   "),
                "Blank",
                "demo",
                "F3",
            ))
            .is_err());
    }
}
