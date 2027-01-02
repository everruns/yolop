//! The setup menu is snapshotted so an external settings edit cannot change
//! the action under a highlighted row between drawing and pressing Enter.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Home,
    Keys,
    Add,
    Manage(usize),
    Disconnect(usize),
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Go(Section),
    Configure(usize),
    EnterKey(usize),
    Models(usize),
    Favorites,
    Logout(usize),
    Close,
}

#[derive(Clone, Debug)]
pub(crate) struct Menu {
    pub title: String,
    pub hint: String,
    pub rows: Vec<Row>,
    pub selected: usize,
    section: Section,
}

#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub label: &'static str,
    pub hint: String,
    action: Action,
}

impl Menu {
    pub fn footer(&self) -> &'static str {
        if self.section == Section::Home {
            "Enter select · w browser · Esc cancel"
        } else {
            "Enter select · w browser · Esc back"
        }
    }
}

impl App {
    pub(crate) fn start_setup_home(&mut self) {
        self.pending_list_model = None;
        self.show_setup_section(Section::Home, 0);
    }

    fn show_setup_section(&mut self, section: Section, selected: usize) {
        use Action::*;
        let settings = self.settings.snapshot();
        let connected = |p| crate::capabilities::model_discovery::provider_is_usable(&settings, p);
        let mut rows = Vec::new();
        let mut add = |label, hint: &str, action| {
            rows.push(Row {
                label,
                hint: hint.into(),
                action,
            })
        };
        let (title, hint) = match section {
            Section::Home
                if !crate::capabilities::model_discovery::any_provider_connected(&settings) =>
            {
                for (name, label, hint) in [
                    (
                        "codex",
                        "Use my ChatGPT subscription",
                        "Browser or device code",
                    ),
                    (
                        "openrouter",
                        "Sign in with OpenRouter",
                        "Browser or API key",
                    ),
                    ("key", "Use an API key", "Choose a provider"),
                    (
                        "custom",
                        "Use a local server",
                        "Ollama or compatible endpoint",
                    ),
                ] {
                    let action = if name == "key" {
                        Go(Section::Keys)
                    } else {
                        Configure(
                            PROVIDER_OPTIONS
                                .iter()
                                .position(|p| p.name == name)
                                .expect("setup provider"),
                        )
                    };
                    add(label, hint, action);
                }
                ("Set Up Yolop", "How do you want to connect?".to_string())
            }
            Section::Home => {
                for (i, p) in PROVIDER_OPTIONS
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| connected(p.name))
                {
                    let (_, status) = Self::provider_status(&settings, p.name);
                    let badge = if settings.default_provider.as_deref() == Some(p.name) {
                        "Default · "
                    } else {
                        ""
                    };
                    add(p.label, &format!("{badge}{status}"), Go(Section::Manage(i)));
                }
                add("Add provider", "Connect another service", Go(Section::Add));
                add("Favorite models", "Choose, add, move or remove", Favorites);
                add("Done", "Return to conversation", Close);
                let hint = if let Some((p, m)) = &*self.settings.last_failed_model.lock().unwrap() {
                    format!("Turn failed with {p}/{m}. Check access or choose another model.")
                } else if let Some(p) = settings
                    .default_provider
                    .as_deref()
                    .filter(|p| *p != "llmsim")
                {
                    let model = settings
                        .model_for(p)
                        .map(str::to_owned)
                        .or_else(|| {
                            crate::runtime::ProviderChoice::default_for_provider_name(p)
                                .ok()
                                .map(|c| c.model_id().to_owned())
                        })
                        .unwrap_or_default();
                    format!("Default: {p}/{model}")
                } else {
                    "Choose a provider to manage its connection.".into()
                };
                ("Model settings", hint)
            }
            Section::Keys | Section::Add => {
                for (i, p) in PROVIDER_OPTIONS.iter().enumerate() {
                    if p.name == "local"
                        || (section == Section::Keys
                            && matches!(p.name, "codex" | "custom" | "ollama"))
                    {
                        continue;
                    }
                    if section == Section::Add && connected(p.name) {
                        continue;
                    }
                    add(
                        p.label,
                        p.hint,
                        if section == Section::Keys {
                            EnterKey(i)
                        } else {
                            Configure(i)
                        },
                    );
                }
                add("Back", "Return to setup", Go(Section::Home));
                ("Connect a provider", "Choose the service you use.".into())
            }
            Section::Manage(i) => {
                let p = &PROVIDER_OPTIONS[i];
                add(
                    "Choose model",
                    "Select a model for this provider",
                    Models(i),
                );
                if p.name != "ollama" {
                    add(
                        if matches!(p.name, "codex" | "openrouter") {
                            "Sign in again"
                        } else {
                            "Replace credentials"
                        },
                        if p.name == "codex" {
                            "Browser or device code"
                        } else {
                            "Manage access"
                        },
                        Configure(i),
                    );
                }
                if settings.has_token(p.name)
                    || (p.name == "codex" && settings.has_codex_auth())
                    || (p.name == "custom" && settings.base_url_for("custom").is_some())
                {
                    add(
                        "Disconnect",
                        "Remove the saved connection",
                        Go(Section::Disconnect(i)),
                    );
                }
                add("Back", "Return to settings", Go(Section::Home));
                (p.label, Self::provider_status(&settings, p.name).1)
            }
            Section::Disconnect(i) => {
                add("Cancel", "Keep this connection", Go(Section::Manage(i)));
                add("Disconnect", "Forget saved credentials", Logout(i));
                (
                    PROVIDER_OPTIONS[i].label,
                    "Favorites and environment variables stay in place.".into(),
                )
            }
        };
        self.setup_return = None;
        self.setup = Some(SetupStep::Home(Menu {
            section,
            title: title.into(),
            hint,
            selected: selected.min(rows.len() - 1),
            rows,
        }));
    }

    pub(super) async fn handle_home_key(&mut self, key: KeyEvent, mut menu: Menu) {
        match key.code {
            KeyCode::Esc => match menu.section {
                Section::Home => self.setup = None,
                Section::Disconnect(i) => self.show_setup_section(Section::Manage(i), 0),
                _ => self.start_setup_home(),
            },
            KeyCode::Char('w' | 'W') => self.open_web_setup().await,
            KeyCode::Up | KeyCode::Char('k') => {
                menu.selected = select_up(menu.selected);
                self.setup = Some(SetupStep::Home(menu));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                menu.selected = select_down(menu.selected, menu.rows.len());
                self.setup = Some(SetupStep::Home(menu));
            }
            KeyCode::Enter => self.select_home(menu.selected).await,
            KeyCode::Char(ch) if ch.is_ascii_digit() => {
                if let Some(i) = digit_index(ch, menu.rows.len()) {
                    self.select_home(i).await
                }
            }
            _ => {}
        }
    }

    pub(super) async fn select_home(&mut self, index: usize) {
        let Some(SetupStep::Home(menu)) = &self.setup else {
            return;
        };
        let Some(row) = menu.rows.get(index) else {
            return;
        };
        self.setup_return = Some((menu.section, index));
        match row.action {
            Action::Close => {
                self.setup_return = None;
                self.setup = None;
            }
            Action::Go(section) => self.show_setup_section(section, 0),
            Action::Favorites => self.start_model_setup(),
            Action::Models(i) => self.open_model_step(PROVIDER_OPTIONS[i].name),
            Action::Configure(i) => self.open_provider_config(i),
            Action::EnterKey(i) => {
                self.setup = Some(SetupStep::TokenInput {
                    provider: PROVIDER_OPTIONS[i].name.into(),
                    token: String::new(),
                    error: None,
                })
            }
            Action::Logout(i) => {
                self.handle_provider_key(
                    KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()),
                    i,
                )
                .await;
                self.start_setup_home();
            }
        }
    }

    pub(super) fn back_to_setup_home(&mut self) -> bool {
        if let Some((section, index)) = self.setup_return.take() {
            self.show_setup_section(section, index);
            return true;
        }
        false
    }
}
