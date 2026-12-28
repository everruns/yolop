//! Built-in, finite scripts. Only the provider is simulated. Tools run for real,
//! so no command ever interpolates a prompt, path or other untrusted data.
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use clap::{Args, ValueEnum};
use everruns_contracts::{
    Provider, ProviderEndpoint,
    driver_registry::{ChatDriver, LlmCallConfig, LlmResponseStream, Message},
    error::Result,
};
use everruns_llmsim::{LlmSimConfig, LlmSimDriver, SimError, SimToolCall, SimTurn};
use futures::StreamExt;
use serde_json::json;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Scenario {
    Conversation,
    CodingTask,
    LongRunningTool,
    Question,
    ProviderFailure,
    InterruptedStream,
    Background,
    ParallelTools,
}

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct Options {
    /// Run an offline scripted provider. Tool scenarios execute fixed shell commands.
    #[arg(long, value_enum, conflicts_with_all = ["provider", "model", "profile"])]
    simulate: Option<Scenario>,
    /// Milliseconds per provider stream event (default 35, use 0 for tests).
    #[arg(long, requires = "simulate")]
    simulation_delay_ms: Option<u64>,
    /// Release provider calls by creating files 1, 2, ... or run in this directory.
    #[arg(long, requires = "simulate", value_parser = step_directory)]
    simulation_steps: Option<PathBuf>,
    /// Select a repeatable ordering for parallel tool requests.
    #[arg(long, requires = "simulate")]
    simulation_seed: Option<u64>,
}

// Resolve before the host switches workspace or an ACP client supplies a cwd.
fn step_directory(path: &str) -> std::result::Result<PathBuf, String> {
    let dir = std::fs::canonicalize(path).map_err(|err| format!("{path}: {err}"))?;
    if !dir.is_dir() {
        return Err(format!("{path} is not a simulation step directory"));
    }
    Ok(dir)
}

impl Options {
    pub(crate) fn enabled(&self) -> bool {
        self.simulate.is_some()
    }

    pub(crate) fn provider(&self) -> Option<Provider> {
        let turns = self
            .simulate?
            .script(self.simulation_seed.unwrap_or_default());
        Some(Provider::new(
            "llmsim",
            Simulation {
                inner: LlmSimDriver::new(LlmSimConfig::scripted(turns).with_model("llmsim-yolop")),
                steps: self.simulation_steps.clone(),
                next: AtomicUsize::new(1),
                delay: Duration::from_millis(self.simulation_delay_ms.unwrap_or(35)),
            },
        ))
    }
}

/// The built-in demo needs the same structured completion review as a
/// scripted journey. Otherwise the engine tries to parse a greeting as JSON.
pub(crate) fn offline_provider() -> Provider {
    let config = LlmSimConfig::fixed(
        "I'm running in offline mode (llmsim). Run yolop setup or set ANTHROPIC_API_KEY or OPENAI_API_KEY for real responses.",
    ).with_model("llmsim-yolop");
    Provider::new(
        "llmsim",
        Simulation {
            inner: LlmSimDriver::new(config),
            steps: None,
            next: AtomicUsize::new(1),
            delay: Duration::ZERO,
        },
    )
}

fn shell(command: &str) -> SimToolCall {
    SimToolCall {
        name: "bash".into(),
        arguments: json!({"command": command}),
        id: None,
    }
}

impl Scenario {
    fn script(self, seed: u64) -> Vec<SimTurn> {
        use SimTurn::{Assistant, Mixed, ToolCalls};
        let mut script = match self {
            Self::Conversation => vec![
                Assistant(
                    "The sample session expires after one hour. Ask for the boundary case next."
                        .into(),
                ),
                Assistant("At exactly one hour the sample session is expired.".into()),
            ],
            Self::CodingTask | Self::LongRunningTool => {
                let command = if matches!(self, Self::LongRunningTool) {
                    "printf 'checking expiration\n'; sleep 20; printf 'expired session rejected\n'"
                } else {
                    "printf 'checking expiration\n'; sleep 1; printf 'expired session rejected\n'"
                };
                vec![
                    Mixed {
                        text: "Checking the authentication fixture. You can inspect changes or send a correction now.".into(),
                        tool_calls: vec![shell(command)],
                    },
                    Assistant(
                        "Fixture review complete. The sample rejects expired sessions. No files changed.".into()
                    ),
                ]
            }
            Self::Question => vec![
                ToolCalls(vec![SimToolCall {
                    name: "ask_user".into(),
                    id: None,
                    arguments: json!({"questions":[{"kind":"choice","id":"scope","header":"Review",
                    "question":"Which checks should run?", "allow_other":false,
                    "options":[{"label":"Focused","description":"Authentication only"},
                    {"label":"Full","description":"All checks"}]}]}),
                }]),
                Assistant("The simulated question has settled.".into()),
            ],
            Self::ProviderFailure => vec![
                SimTurn::Error(SimError::Authentication),
                Assistant("The simulated provider is available again.".into()),
            ],
            Self::InterruptedStream => vec![SimTurn::StreamStall],
            Self::Background => vec![
                ToolCalls(vec![SimToolCall {
                    name: "spawn_background".into(),
                    id: None,
                    arguments: json!({"tool":"bash","args":{"command":"sleep 8; printf 'background checks finished\n'"}}),
                }]),
                Assistant("Inspect background work while the sample check runs.".into()),
            ],
            Self::ParallelTools => {
                let mut calls = vec![
                    shell("sleep 2; printf 'unit checks\n'"),
                    shell("sleep 4; printf 'integration checks\n'"),
                ];
                if seed % 2 == 1 {
                    calls.reverse();
                }
                vec![
                    ToolCalls(calls),
                    Assistant("Parallel fixture review complete.".into()),
                ]
            }
        };
        // Exhaustion repeats the last assistant response. Never repeat a side effect.
        script.push(Assistant(
            "Simulation continued. The scripted sequence is complete.".into(),
        ));
        script
    }
}

#[derive(Debug)]
struct Simulation {
    inner: LlmSimDriver,
    steps: Option<PathBuf>,
    next: AtomicUsize,
    delay: Duration,
}

#[async_trait]
impl ChatDriver for Simulation {
    async fn chat_completion_stream(
        &self,
        endpoint: &ProviderEndpoint,
        messages: Vec<Message>,
        config: &LlmCallConfig,
    ) -> Result<LlmResponseStream> {
        // The engine checks completed answers with a separate structured call.
        // It must never consume a user-facing script step or wait for a permit.
        if config
            .metadata
            .get("purpose")
            .is_some_and(|p| p == "completion_review")
        {
            return LlmSimDriver::new(LlmSimConfig::fixed(
                r#"{"state":"achieved","reason":"scripted response delivered"}"#,
            ))
            .chat_completion_stream(endpoint, messages, config)
            .await;
        }
        // llmsim handles engine summaries separately from the scripted turns.
        if matches!(
            config.metadata.get("purpose").map(String::as_str),
            Some("compaction_summary" | "continuity_summary")
        ) {
            return self
                .inner
                .chat_completion_stream(endpoint, messages, config)
                .await;
        }
        if let Some(dir) = &self.steps {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let permit = dir.join(n.to_string());
            let run = dir.join("run");
            if !permit.is_file() && !run.is_file() {
                // Unique per waiter. Dropping the future on cancellation removes
                // its marker without clobbering another session's status.
                let _marker = tempfile::Builder::new()
                    .prefix(&format!("waiting-for-{n}."))
                    .tempfile_in(dir)
                    .map_err(|err| tracing::warn!(?permit, %err, "cannot mark simulation wait"));
                tracing::info!(?permit, "waiting for simulation permit");
                while !permit.is_file() && !run.is_file() {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
        let stream = self
            .inner
            .chat_completion_stream(endpoint, messages, config)
            .await?;
        let delay = self.delay;
        if delay.is_zero() {
            return Ok(stream);
        }
        Ok(Box::pin(stream.then(move |event| async move {
            tokio::time::sleep(delay).await;
            event
        })))
    }

    fn supports_response_format(&self, model: &str) -> bool {
        self.inner.supports_response_format(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn engine_calls_skip_permits_and_event_delay() {
        let dir = tempfile::tempdir().unwrap();
        let driver = Simulation {
            inner: LlmSimDriver::new(LlmSimConfig::fixed("summary")),
            steps: Some(dir.path().into()),
            next: AtomicUsize::new(1),
            delay: Duration::from_secs(30),
        };
        let endpoint = ProviderEndpoint::default();
        for purpose in [
            "completion_review",
            "compaction_summary",
            "continuity_summary",
        ] {
            let mut config = LlmCallConfig::default();
            config.metadata.insert("purpose".into(), purpose.into());
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut stream = driver
                    .chat_completion_stream(&endpoint, vec![], &config)
                    .await
                    .unwrap();
                stream.next().await.unwrap().unwrap();
            })
            .await
            .expect("engine calls must not wait for a user step");
            assert_eq!(driver.next.load(Ordering::Relaxed), 1);
        }

        let config = LlmCallConfig::default();
        let call = driver.chat_completion_stream(&endpoint, vec![], &config);
        let mut call = Box::pin(call);
        assert!(futures::poll!(&mut call).is_pending());
        let marker = std::fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            marker
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("waiting-for-1.")
        );
        drop(call);
        assert!(!marker.exists());
    }

    #[test]
    fn every_script_has_a_repeatable_side_effect_free_tail() {
        for scenario in Scenario::value_variants() {
            let script = scenario.script(0);
            assert_eq!(script, scenario.script(0));
            assert!(matches!(script.last(), Some(SimTurn::Assistant(_))));
        }
        assert_ne!(
            Scenario::ParallelTools.script(0),
            Scenario::ParallelTools.script(1)
        );
    }

    #[test]
    fn simulation_never_silently_overrides_an_explicit_model() {
        for option in [
            ["--provider", "openai"],
            ["--model", "openai/test"],
            ["--profile", "work"],
        ] {
            assert!(
                crate::Cli::try_parse_from([
                    "yolop",
                    "--simulate",
                    "conversation",
                    option[0],
                    option[1]
                ])
                .is_err()
            );
        }
        assert!(crate::Cli::try_parse_from(["yolop", "--simulation-delay-ms", "1"]).is_err());
        assert!(
            crate::Cli::try_parse_from(["yolop", "--simulate", "conversation", "--acp"]).is_ok()
        );
    }
}
