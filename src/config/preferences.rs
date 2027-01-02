//! Two independently saved groups. Agent defaults follow the active profile.
//! App preferences always belong to this installation.
use super::{
    ApprovalMode, Settings, SettingsStore, WorktreesMode, file_fingerprint, profile, save_table_to,
};
use std::hash::{DefaultHasher, Hash, Hasher};
use toml::{Table, Value};

#[derive(Hash)]
pub(crate) enum Preferences {
    Agent {
        approval: ApprovalMode,
        worktrees: WorktreesMode,
        turns: u64,
        tokens: u64,
        seconds: u64,
    },
    App {
        theme: Option<String>,
        speed: Option<String>,
        attribution: bool,
        wake: bool,
        setup: bool,
    },
}

impl Preferences {
    pub fn agent(s: &Settings) -> Self {
        Self::Agent {
            approval: s.approval_mode,
            worktrees: s.worktrees,
            turns: s.continuation_max_turns,
            tokens: s.continuation_max_tokens,
            seconds: s.continuation_max_seconds,
        }
    }
    pub fn app(s: &Settings) -> Self {
        Self::App {
            theme: s.theme.clone(),
            speed: s.speed.clone(),
            attribution: s.attribution,
            wake: s.proactive_wake,
            setup: s.acp_setup_page,
        }
    }
    // Compare only the visible group so credential refreshes never invalidate an edit.
    pub fn revision(&self) -> String {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish().to_string()
    }

    fn values(&self) -> Table {
        let mut t = Table::new();
        match self {
            Self::Agent {
                approval,
                worktrees,
                turns,
                tokens,
                seconds,
            } => {
                t.insert("approval_mode".into(), approval.as_str().into());
                t.insert("worktrees".into(), worktrees.as_str().into());
                t.insert(
                    "continuation_max_turns".into(),
                    Value::Integer(*turns as i64),
                );
                t.insert(
                    "continuation_max_tokens".into(),
                    Value::Integer(*tokens as i64),
                );
                t.insert(
                    "continuation_max_seconds".into(),
                    Value::Integer(*seconds as i64),
                );
            }
            Self::App {
                theme,
                speed,
                attribution,
                wake,
                setup,
            } => {
                t.insert("theme".into(), theme.as_deref().unwrap_or("yolop").into());
                t.insert("speed".into(), speed.as_deref().unwrap_or("default").into());
                t.insert("attribution".into(), (*attribution).into());
                t.insert("proactive_wake".into(), (*wake).into());
                t.insert("acp_setup_page".into(), (*setup).into());
            }
        }
        t
    }
}

impl SettingsStore {
    pub(crate) fn save_preferences(
        &self,
        edit: Preferences,
        revision: &str,
        reset: bool,
    ) -> Result<(), &'static str> {
        let failure = "Couldn’t save settings. Check the configuration file and its permissions.";
        let mut guard = self.lock_fresh_for_update().map_err(|_| failure)?;
        let agent = matches!(edit, Preferences::Agent { .. });
        let group = if agent {
            Preferences::agent
        } else {
            Preferences::app
        };
        let current = group(&guard.effective());
        if current.revision() != revision {
            return Err(
                "Settings changed elsewhere. Review the current values before saving again.",
            );
        }
        let profile = guard.profile.as_ref().filter(|_| agent);
        let path = profile.map_or(self.path.as_path(), |p| p.path.as_path());
        // Patch the original table so unrelated keys and profile instructions survive.
        let mut table: Table = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|_| failure)?,
            Err(e) if profile.is_none() && e.kind() == std::io::ErrorKind::NotFound => Table::new(),
            Err(_) => return Err(failure),
        };
        let before = current.values();
        let defaults = group(&Settings::default()).values();
        for (key, value) in edit.values() {
            if !reset && before.get(&key) == Some(&value) {
                continue;
            }
            if reset || (profile.is_none() && defaults.get(&key) == Some(&value)) {
                table.remove(&key);
            } else {
                table.insert(key, value);
            }
        }
        if let Some(p) = profile {
            let active = profile::ActiveProfile::from_table(p.name.clone(), p.path.clone(), &table)
                .map_err(|_| failure)?;
            save_table_to(path, &table).map_err(|_| failure)?;
            guard.profile_fingerprint = file_fingerprint(path);
            guard.profile = Some(active);
        } else {
            save_table_to(path, &table).map_err(|_| failure)?;
            guard.base = Settings::from_table(&table);
            guard.base_fingerprint = file_fingerprint(&self.path);
        }
        Ok(())
    }
}
