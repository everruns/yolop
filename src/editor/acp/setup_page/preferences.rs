//! Deliberate, task-oriented editors. No arbitrary config keys or secrets.
use super::{HashMap, SettingsStore, html_escape as esc};
use crate::config::{ApprovalMode, Settings, WorktreesMode, preferences::Preferences};
use crate::tui::fullscreen::theme_names;
use std::fmt::Write;

pub(super) fn save(
    store: &SettingsStore,
    section: &str,
    form: &HashMap<String, String>,
) -> Result<String, String> {
    let get = |k: &str| {
        form.get(k)
            .map(String::as_str)
            .ok_or("Incomplete form. Review the settings and try again.")
    };
    let number = |k: &str| {
        get(k)?
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && *n <= i64::MAX as u64)
            .ok_or("Use positive whole numbers for all three limits.")
    };
    let reset = get("operation")? == "restore";
    let edit = match (section, reset) {
        ("agent", true) => Preferences::agent(&Settings::default()),
        ("app", true) => Preferences::app(&Settings::default()),
        ("agent", false) => Preferences::Agent {
            approval: ApprovalMode::parse(get("approval")?).ok_or("Choose an approval level.")?,
            worktrees: WorktreesMode::parse(get("worktrees")?)
                .ok_or("Choose a worktree policy.")?,
            turns: number("turns")?,
            tokens: number("tokens")?,
            seconds: number("seconds")?,
        },
        ("app", false) => {
            let theme = get("theme")?;
            if !theme_names().contains(&theme) {
                return Err("Choose a bundled theme.".into());
            }
            Preferences::App {
                theme: (theme != "yolop").then(|| theme.to_string()),
                speed: crate::runtime::speed::parse_speed(get("speed")?)
                    .map_err(|_| "Choose a service tier.")?,
                wake: form.contains_key("wake"),
                attribution: form.contains_key("attribution"),
                setup: form.contains_key("setup"),
            }
        }
        _ => return Err("Unknown settings section.".into()),
    };
    store.save_preferences(edit, get("revision")?, reset)?;
    Ok(if reset {
        "Defaults restored."
    } else {
        "Settings saved."
    }
    .into())
}

fn options(current: &str, choices: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (value, label) in choices {
        let selected = if current.eq_ignore_ascii_case(value) {
            "selected"
        } else {
            ""
        };
        write!(
            out,
            r#"<option value="{}" {selected}>{}</option>"#,
            esc(value),
            esc(label)
        )
        .unwrap();
    }
    out
}

fn agent(s: &Settings) -> String {
    let mut out = String::from(
        r#"<fieldset><legend>When should Yolop ask first?</legend><small>These instructions guide the agent. They do not enforce a security boundary.</small><div class="choices">"#,
    );
    for (level, label, hint) in [
        (
            ApprovalMode::Protective,
            "Protective",
            "Ask before making any changes.",
        ),
        (
            ApprovalMode::Normal,
            "Normal",
            "Ask before destructive actions or sharing work externally.",
        ),
        (ApprovalMode::Off, "Off", "Act without asking for approval."),
    ] {
        let checked = if s.approval_mode == level {
            "checked"
        } else {
            ""
        };
        write!(out,r#"<label><input type="radio" name="approval" value="{level}" {checked} required>{label}<small>{hint}</small></label>"#).unwrap();
    }
    let worktrees = options(
        s.worktrees.as_str(),
        &[
            ("auto", "For implementation tasks"),
            ("always", "Always in Git repositories"),
            ("off", "Use the current directory"),
        ],
    );
    write!(out,r#"</div></fieldset>
<label class="setting"><span>Git worktrees<small>Keep changes in a separate working directory.</small></span><select name="worktrees">{worktrees}</select></label>
<fieldset><legend>Automatic continuations</legend><small>Limit how long Yolop can keep working after the initial turn. Productive tool use restarts the time window.</small>
<div class="choices">
<label>Extra turns<input type="number" name="turns" min="1" required value="{}"></label>
<label>Token budget<input type="number" name="tokens" min="1" required value="{}"></label>
<label>Idle seconds<input type="number" name="seconds" min="1" required value="{}"></label>
</div></fieldset>"#,s.continuation_max_turns,s.continuation_max_tokens,s.continuation_max_seconds).unwrap();
    out
}

fn app(s: &Settings) -> String {
    let themes: Vec<_> = theme_names().into_iter().map(|t| (t, t)).collect();
    let theme = options(s.theme().unwrap_or("yolop"), &themes);
    let speed = options(
        s.speed().unwrap_or("default"),
        &[
            ("default", "Standard"),
            ("flex", "Flex · lower cost"),
            ("fast", "Fast"),
            ("ultrafast", "Ultrafast"),
            ("priority", "Priority (legacy)"),
        ],
    );
    let mut out = format!(
        r#"<label class="setting"><span>Terminal theme<small>Applies the next time you start the terminal interface.</small></span><select name="theme">{theme}</select></label>
<label class="setting"><span>OpenAI service tier<small>Only for supported models. Faster tiers can cost more. YOLOP_SPEED takes precedence.</small></span><select name="speed">{speed}</select></label>"#
    );
    for (key, label, hint, on) in [
        (
            "wake",
            "Resume after background work",
            "Start a new turn automatically when a background task finishes in the terminal.",
            s.proactive_wake,
        ),
        (
            "attribution",
            "Credit Yolop",
            "Include attribution in commits and pull requests.",
            s.attribution,
        ),
        (
            "setup",
            "Allow setup from editors",
            "Let ACP clients open this local page. You can always run yolop setup ui from a shell.",
            s.acp_setup_page,
        ),
    ] {
        let checked = if on { "checked" } else { "" };
        write!(out,r#"<label class="setting"><span>{label}<small>{hint}</small></span><input type="checkbox" name="{key}" {checked}></label>"#).unwrap();
    }
    out
}

pub(super) fn editor(s: &Settings, section: &str, action: &str, profile: Option<&str>) -> String {
    let (fields, revision, scope) = if section == "agent" {
        (
            agent(s),
            Preferences::agent(s).revision(),
            profile
                .map(|p| format!("Profile · {}", esc(p)))
                .unwrap_or_else(|| "All profiles without overrides".into()),
        )
    } else {
        (
            app(s),
            Preferences::app(s).revision(),
            "All profiles on this device".into(),
        )
    };
    let reset = if section == "agent" && profile.is_some() {
        "Remove this profile’s agent overrides and inherit global settings"
    } else {
        "Restore this section to Yolop defaults"
    };
    format!(
        r#"<form class="prefs" action="{action}" method="post">
<input type="hidden" name="revision" value="{revision}"><div class="eyebrow">{scope}</div>
{fields}
<div class="between actions"><details><summary>Reset section</summary><p>{reset}.</p><button name="operation" value="restore" formnovalidate>Confirm reset</button></details>
<button class="primary" name="operation" value="preferences">Save settings</button></div></form>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_only_changed_profile_values_and_rejects_invalid_or_stale_forms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let base = "continuation_max_turns = 8\n[tokens]\nopenai='private'\n";
        std::fs::write(&path, base).unwrap();
        std::fs::create_dir_all(dir.path().join("profiles/writer/skills")).unwrap();
        let profile = dir.path().join("profiles/writer.toml");
        std::fs::write(&profile, "worktrees = 'always'").unwrap();
        let store = SettingsStore::open_with_profile(path.clone(), "writer").unwrap();
        let mut form = HashMap::from([
            ("operation".into(), "preferences".into()),
            (
                "revision".into(),
                Preferences::agent(&store.snapshot()).revision(),
            ),
            ("approval".into(), "protective".into()),
            ("worktrees".into(), "always".into()),
            ("turns".into(), "8".into()),
            ("seconds".into(), "600".into()),
            ("tokens".into(), "0".into()),
        ]);
        assert!(save(&store, "agent", &form).is_err());
        assert_eq!(
            std::fs::read_to_string(&profile).unwrap(),
            "worktrees = 'always'"
        );
        form.insert("tokens".into(), "32000".into());
        save(&store, "agent", &form).unwrap();
        assert!(save(&store, "agent", &form).is_err());
        let saved = std::fs::read_to_string(&profile).unwrap();
        assert!(!saved.contains("continuation_max_turns"));
        assert!(store.snapshot().skills_dir.is_some());
        assert_eq!(store.snapshot().continuation_max_tokens, 32000);
        assert_eq!(store.snapshot().approval_mode, ApprovalMode::Protective);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), base);
        form.insert(
            "revision".into(),
            Preferences::agent(&store.snapshot()).revision(),
        );
        form.insert("operation".into(), "restore".into());
        save(&store, "agent", &form).unwrap();
        assert_eq!(store.snapshot().worktrees, WorktreesMode::Auto);
        assert_eq!(store.snapshot().continuation_max_turns, 8);
    }

    #[test]
    fn app_form_shows_current_choices_and_saves_only_what_it_offers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "[tokens]\nopenai='private'\n").unwrap();
        let store = SettingsStore::open(path.clone());
        let revision = Preferences::app(&store.snapshot()).revision();
        let page = editor(&store.snapshot(), "app", "/act", None);
        assert!(page.contains(r#"<option value="yolop" selected>"#));
        assert!(page.contains(r#"<option value="default" selected>Standard"#));
        assert!(page.contains(&format!(r#"name="revision" value="{revision}""#)));
        assert!(page.contains("All profiles on this device") && !page.contains("private"));

        let theme = theme_names()[1];
        let mut form: HashMap<String, String> = HashMap::from([
            ("operation".into(), "preferences".into()),
            ("revision".into(), revision),
            ("theme".into(), "no-such-theme".into()),
            ("speed".into(), "fast".into()),
            ("wake".into(), "on".into()),
        ]);
        assert!(save(&store, "app", &form).unwrap_err().contains("theme"));
        form.insert("theme".into(), theme.into());
        form.insert("speed".into(), "warp".into());
        assert!(
            save(&store, "app", &form)
                .unwrap_err()
                .contains("service tier")
        );
        form.insert("speed".into(), "fast".into());
        assert_eq!(save(&store, "app", &form).unwrap(), "Settings saved.");

        let saved = store.snapshot();
        assert_eq!(saved.theme(), Some(theme));
        assert!(saved.proactive_wake && !saved.attribution && !saved.acp_setup_page);
        assert!(saved.has_token("openai"), "unrelated keys survive");
        let page = editor(&saved, "app", "/act", None);
        assert!(page.contains(&format!(r#"<option value="{theme}" selected>"#)));
        assert!(
            page.contains(r#"name="wake" checked"#) && !page.contains(r#"name="setup" checked"#)
        );

        form.insert("operation".into(), "restore".into());
        form.insert("revision".into(), Preferences::app(&saved).revision());
        assert_eq!(save(&store, "app", &form).unwrap(), "Defaults restored.");
        assert_eq!(
            Preferences::app(&store.snapshot()).revision(),
            Preferences::app(&Settings::default()).revision()
        );
        assert!(save(&store, "other", &form).is_err());
        form.remove("revision");
        assert!(
            save(&store, "app", &form)
                .unwrap_err()
                .contains("Incomplete form")
        );
        assert!(store.snapshot().has_token("openai"));
    }

    #[test]
    fn agent_form_names_its_scope_and_what_a_reset_does() {
        let settings = Settings::default();
        let page = editor(&settings, "agent", "/act", None);
        assert!(page.contains("All profiles without overrides"));
        assert!(page.contains("Restore this section to Yolop defaults"));
        assert_eq!(page.matches(r#"name="approval""#).count(), 3);
        assert!(page.contains(&format!(
            r#"name="turns" min="1" required value="{}""#,
            settings.continuation_max_turns
        )));
        let page = editor(&settings, "agent", "/act", Some("a<b"));
        assert!(page.contains("Profile · a&lt;b"));
        assert!(page.contains("inherit global settings"));
    }
}
