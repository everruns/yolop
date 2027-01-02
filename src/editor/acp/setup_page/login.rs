//! The callback runs independently so Cancel, Back and Done stay responsive.
//! Dropping the page aborts its login. Only a matching confirmation saves it.
use super::{setup_token, view};
use crate::{
    auth,
    config::{CodexAuth, Settings, SettingsStore},
};
use std::sync::Arc;
use tokio::task::JoinSet;

pub(super) enum Credential {
    OpenRouter(String),
    ChatGpt(Box<CodexAuth>),
}

pub(super) struct Login {
    id: String,
    provider: String,
    manage: bool,
    task: JoinSet<anyhow::Result<Credential>>,
    ready: Option<Credential>,
    device_code: tokio::sync::watch::Receiver<Option<(String, String)>>,
}

impl Login {
    pub fn start(provider: &str, settings: Arc<SettingsStore>, manage: bool, device: bool) -> Self {
        let mut task = JoinSet::new();
        let chatgpt = provider == "codex";
        let (send, device_code) = tokio::sync::watch::channel(None);
        task.spawn(async move {
            if device {
                let client = auth::codex::device_sign_in_client_id(&settings.snapshot())?;
                let login = auth::codex::start_device_login(&client).await?;
                send.send_replace(Some((
                    login.verification_uri.clone(),
                    login.user_code.clone(),
                )));
                auth::codex::complete_device_login(login)
                    .await
                    .map(|v| Credential::ChatGpt(Box::new(v)))
            } else if chatgpt {
                drop(send);
                auth::codex::sign_in_with_browser(&settings)
                    .await
                    .map(|v| Credential::ChatGpt(Box::new(v)))
            } else {
                drop(send);
                auth::openrouter::login_with_browser()
                    .await
                    .map(Credential::OpenRouter)
            }
        });
        Self::tracking(provider, manage, task, device_code)
    }

    fn tracking(
        provider: &str,
        manage: bool,
        task: JoinSet<anyhow::Result<Credential>>,
        device_code: tokio::sync::watch::Receiver<Option<(String, String)>>,
    ) -> Self {
        Self {
            id: setup_token(),
            provider: provider.into(),
            manage,
            task,
            ready: None,
            device_code,
        }
    }

    /// A sign-in whose provider side the test plays: it shows the code and
    /// finishes the task when it wants.
    #[cfg(test)]
    pub(super) fn scripted(
        provider: &str,
        manage: bool,
        outcome: impl Future<Output = anyhow::Result<Credential>> + Send + 'static,
    ) -> (
        Self,
        tokio::sync::watch::Sender<Option<(String, String)>>,
        String,
    ) {
        let mut task = JoinSet::new();
        task.spawn(outcome);
        let (send, device_code) = tokio::sync::watch::channel(None);
        let login = Self::tracking(provider, manage, task, device_code);
        let id = login.id.clone();
        (login, send, id)
    }

    pub fn matches(&self, id: &str, provider: &str, manage: bool) -> bool {
        self.id == id && self.provider == provider && self.manage == manage
    }

    pub fn credential(&self) -> Option<&Credential> {
        self.ready.as_ref()
    }

    fn form(&self, token: &str) -> String {
        let manage = if self.manage { view::MANAGE } else { "" };
        format!(
            r#"<form method="post" action="/setup?t={token}">{manage}<input type="hidden" name="login" value="{}"><input type="hidden" name="provider" value="{}">"#,
            self.id, self.provider
        )
    }

    pub fn waiting(&self, token: &str) -> String {
        let name = super::provider_label(&self.provider);
        let instruction = match &*self.device_code.borrow() {
            Some((uri, code)) => format!(
                "Open <strong>{}</strong> on your other device and enter <code>{}</code>. Keep this code private.",
                super::html_escape(uri),
                super::html_escape(code)
            ),
            None if self.device_code.has_changed().is_ok() => "Preparing sign-in…".to_string(),
            None => "Approve access in the sign-in tab, then return here to save your connection."
                .to_string(),
        };
        view::shell(
            "",
            &format!(
                r#"<h1>Waiting for {name}</h1><p>{instruction}</p>{}<button name="operation" value="cancel">Cancel sign-in</button></form>"#,
                self.form(token)
            ),
            true,
            &format!(
                r#"<meta http-equiv="refresh" content="2;url=/setup?login={}&amp;t={token}">"#,
                self.id
            ),
        )
    }
}

pub(super) fn status(
    login: &mut Option<Login>,
    id: &str,
    token: &str,
    s: &Settings,
    error: Option<String>,
) -> String {
    let Some(login) = login.as_mut().filter(|l| l.id == id) else {
        return view::shell(
            "",
            &format!(r#"<h1>Sign-in expired</h1><a href="/setup?t={token}">Return to setup</a>"#),
            true,
            "",
        );
    };
    let name = super::provider_label(&login.provider);
    if login.ready.is_none() {
        match login.task.try_join_next() {
            Some(Ok(Ok(value))) => login.ready = Some(value),
            None if !login.task.is_empty() => return login.waiting(token),
            _ => {
                return view::shell(
                    "",
                    &format!(
                        r#"<h1>Couldn’t sign in to {name}</h1><p>Check that your browser can open on this device, then try again.</p>{}<button name="operation" value="cancel">Return to setup</button></form>"#,
                        login.form(token)
                    ),
                    true,
                    "",
                );
            }
        }
    }
    view::shell(
        "",
        &format!(
            r#"<h1>Save {name} connection</h1>{}{}{}<button name="operation" value="cancel" formnovalidate>Cancel</button></form>"#,
            view::notice(error.map(Err)),
            login.form(token),
            view::model_fields(
                s,
                &login.provider,
                login.manage,
                "confirm",
                view::save_label(login.manage)
            )
        ),
        true,
        "",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Arc<SettingsStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SettingsStore::open(dir.path().join("settings.toml")));
        (dir, store)
    }

    async fn settled(login: &mut Option<Login>, id: &str, settings: &Settings) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let page = status(login, id, "page", settings, None);
                if !page.contains("<h1>Waiting for") {
                    return page;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the sign-in settles")
    }

    #[tokio::test]
    async fn a_device_sign_in_shows_its_code_then_asks_before_saving() {
        let (_dir, store) = store();
        let settings = store.snapshot();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let (login, code, id) = Login::scripted("codex", true, async move {
            finished.await?;
            Ok(Credential::ChatGpt(Box::new(
                auth::codex::auth_from_access_token("sample-secret".into()),
            )))
        });
        let mut login = Some(login);

        let page = status(&mut login, &id, "page", &settings, None);
        assert!(page.contains("Waiting for ChatGPT / Codex") && page.contains("Preparing sign-in"));
        assert!(page.contains(r#"http-equiv="refresh""#), "the page polls");

        code.send_replace(Some(("https://example.test/<d>".into(), "AB&CD".into())));
        let page = status(&mut login, &id, "page", &settings, None);
        assert!(page.contains("https://example.test/&lt;d&gt;") && page.contains("AB&amp;CD"));

        finish.send(()).unwrap();
        let page = settled(&mut login, &id, &settings).await;
        assert!(page.contains("Save ChatGPT / Codex connection"));
        assert!(page.contains("Save changes") && page.contains(view::MANAGE));
        assert!(!page.contains("sample-secret"));
        assert!(
            !store.snapshot().has_codex_auth(),
            "nothing is saved before the user confirms"
        );

        let page = status(
            &mut login,
            &id,
            "page",
            &settings,
            Some("No such model".into()),
        );
        assert!(page.contains(r#"role="alert">No such model"#));
        let login = login.unwrap();
        assert!(login.credential().is_some());
        assert!(login.matches(&id, "codex", true));
        assert!(!login.matches(&id, "codex", false) && !login.matches("other", "codex", true));
    }

    #[tokio::test]
    async fn a_browser_sign_in_points_at_the_other_tab() {
        let (_dir, store) = store();
        let (login, code, id) = Login::scripted("openrouter", false, std::future::pending());
        drop(code);
        let mut login = Some(login);
        let page = status(&mut login, &id, "page", &store.snapshot(), None);
        assert!(page.contains("Approve access in the sign-in tab"));
        assert!(!page.contains(view::MANAGE));
    }

    #[tokio::test]
    async fn a_failed_or_unknown_sign_in_offers_the_way_back() {
        let (_dir, store) = store();
        // Rejected before any request leaves the machine.
        store
            .set_chatgpt_client_id(Some("not a client id".into()))
            .unwrap();
        let login = Login::start("codex", store.clone(), false, true);
        let id = login.id.clone();
        let mut login = Some(login);
        let page = settled(&mut login, &id, &store.snapshot()).await;
        assert!(page.contains("Couldn’t sign in to ChatGPT / Codex"));
        assert!(page.contains("Return to setup"));

        let page = status(&mut login, "stale", "page", &store.snapshot(), None);
        assert!(page.contains("Sign-in expired") && page.contains("/setup?t=page"));
    }
}
