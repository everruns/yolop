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
        Self {
            id: setup_token(),
            provider: provider.into(),
            manage,
            task,
            ready: None,
            device_code,
        }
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
