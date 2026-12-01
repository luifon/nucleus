//! Shared read models for the operator's Home views.
mod calendar;
mod queue;
pub use queue::{attention_home, project_history, AttentionHome};
mod vault;

pub use calendar::{
    accept, calendar, AcceptRefused, Calendar, CalendarAccept, CalendarPeriod, Reply,
};
pub use vault::{vault_home, VaultHome};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    process::Stdio,
};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum WidgetId {
    Attention,
    Calendars,
    StudyProgress,
    Projects,
    Areas,
    RecentNotes,
    Wellbeing,
    SystemLines,
}

#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(export)]
pub struct HomeWidget {
    pub id: WidgetId,
    #[serde(default)]
    pub filters: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HomeConfig {
    pub widgets: Vec<HomeWidget>,
    /// Folder names (any depth, case-insensitive) whose notes never appear
    /// in Recent Notes. Empty by default; set in the untracked nucleus.toml.
    pub recent_exclude_folders: Vec<String>,
}

impl Default for HomeConfig {
    fn default() -> Self {
        Self {
            widgets: vec![HomeWidget {
                id: WidgetId::Attention,
                filters: vec![],
            }],
            recent_exclude_folders: vec![],
        }
    }
}

impl HomeConfig {
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for widget in &self.widgets {
            ensure!(
                widget.id != WidgetId::SystemLines,
                "[home] widget 'system-lines' is reserved and is not available yet"
            );
            ensure!(
                seen.insert(widget.id),
                "[home] duplicate widget id {:?}",
                widget.id
            );
        }
        Ok(())
    }

    pub fn has(&self, id: WidgetId) -> bool {
        self.widgets.iter().any(|widget| widget.id == id)
    }
}

/// Private source identifiers are supplied through the environment.
#[derive(Clone, Default)]
pub struct Sources {
    pub calendar_app: Option<PathBuf>,
    pub attention_colors: BTreeMap<String, String>,
    pub calendar_colors: BTreeMap<String, String>,
    pub study_runtime: Option<PathBuf>,
    pub study_reader: Option<PathBuf>,
    pub study_state: Option<PathBuf>,
    pub study_note: Option<String>,
    pub study_title: Option<String>,
    pub study_link_label: Option<String>,
    pub wellbeing_dir: Option<String>,
    pub wellbeing_note: Option<String>,
    pub project_repos: BTreeMap<String, PathBuf>,
    pub warnings: Vec<WidgetId>,
}

impl Sources {
    pub fn from_env() -> Self {
        Self::from_settings(|key| std::env::var(key).ok())
    }

    fn from_settings(get: impl Fn(&str) -> Option<String>) -> Self {
        let setting = |key| get(key).filter(|value| !value.trim().is_empty());
        fn json_setting<T: serde::de::DeserializeOwned + Default>(
            value: Option<String>,
            key: &'static str,
            widget: WidgetId,
            warnings: &mut Vec<WidgetId>,
        ) -> T {
            let Some(value) = value else {
                return T::default();
            };
            match serde_json::from_str(&value) {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(
                        setting = key,
                        "invalid optional Home setting; using defaults"
                    );
                    warnings.push(widget);
                    T::default()
                }
            }
        }
        let mut warnings = Vec::new();
        Self {
            calendar_app: setting("NUCLEUS_HOME_CALENDAR_APP")
                .map(|value| crate::config::expand_home(&value)),
            study_runtime: setting("NUCLEUS_HOME_STUDY_RUNTIME")
                .map(|value| crate::config::expand_home(&value)),
            study_reader: setting("NUCLEUS_HOME_STUDY_READER")
                .map(|value| crate::config::expand_home(&value)),
            study_state: setting("NUCLEUS_HOME_STUDY_STATE")
                .map(|value| crate::config::expand_home(&value)),
            study_note: setting("NUCLEUS_HOME_STUDY_NOTE"),
            study_title: setting("NUCLEUS_HOME_STUDY_TITLE"),
            study_link_label: setting("NUCLEUS_HOME_STUDY_LINK_LABEL"),
            wellbeing_dir: setting("NUCLEUS_HOME_WELLBEING_DIR"),
            wellbeing_note: setting("NUCLEUS_HOME_WELLBEING_NOTE"),
            project_repos: json_setting(
                setting("NUCLEUS_HOME_PROJECT_REPOS"),
                "NUCLEUS_HOME_PROJECT_REPOS",
                WidgetId::Projects,
                &mut warnings,
            ),
            attention_colors: json_setting(
                setting("NUCLEUS_HOME_ATTENTION_COLORS"),
                "NUCLEUS_HOME_ATTENTION_COLORS",
                WidgetId::Attention,
                &mut warnings,
            ),
            calendar_colors: json_setting(
                setting("NUCLEUS_HOME_CALENDAR_COLORS"),
                "NUCLEUS_HOME_CALENDAR_COLORS",
                WidgetId::Calendars,
                &mut warnings,
            ),
            warnings,
        }
    }
}

const MAX_FEED_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Deserialize, Serialize, TS)]
#[ts(export)]
pub struct StudyProgress {
    pub refreshed_at: String,
    pub total: StudyItem,
    pub classes: Vec<StudyItem>,
}

#[derive(Deserialize, Serialize, TS)]
#[ts(export)]
pub struct StudyItem {
    pub name: String,
    pub exact: bool,
    pub total_seconds: f64,
    pub completed_seconds: f64,
}

pub async fn study(sources: &Sources) -> Result<StudyProgress> {
    let runtime = sources
        .study_runtime
        .as_ref()
        .context("study runtime is not configured")?;
    let reader = sources
        .study_reader
        .as_ref()
        .context("study reader is not configured")?;
    let state = sources
        .study_state
        .as_ref()
        .context("study state is not configured")?;
    let mut command = tokio::process::Command::new(runtime);
    command.args([reader, state]);
    let output = command_output(&mut command, 10)
        .await
        .context("running study reader")?;
    serde_json::from_slice(&output).context("invalid study feed")
}

pub(super) async fn command_output(
    command: &mut tokio::process::Command,
    seconds: u64,
) -> Result<Vec<u8>> {
    let (status, bytes) = command_status(command, std::time::Duration::from_secs(seconds)).await?;
    ensure!(status.success(), "source command failed ({status})");
    Ok(bytes)
}

pub(super) async fn command_status(
    command: &mut tokio::process::Command,
    duration: std::time::Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = tokio::time::timeout(duration, async {
        let mut out = Vec::new();
        child
            .stdout
            .take()
            .context("source output unavailable")?
            .take(MAX_FEED_BYTES + 1)
            .read_to_end(&mut out)
            .await?;
        ensure!(
            out.len() as u64 <= MAX_FEED_BYTES,
            "source output is too large"
        );
        Ok((child.wait().await?, out))
    })
    .await;
    if let Ok(Ok(result)) = result {
        return Ok(result);
    }
    child.kill().await.context("reaping source command")?;
    result.context("source command timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_optional_settings_default_only_the_affected_widgets() {
        let sources = Sources::from_settings(|key| match key {
            "NUCLEUS_HOME_CALENDAR_COLORS" => Some("{broken".into()),
            "NUCLEUS_HOME_PROJECT_REPOS" => Some("[]".into()),
            "NUCLEUS_HOME_ATTENTION_COLORS" => Some(r##"{"Example":"#fff"}"##.into()),
            _ => None,
        });
        assert_eq!(sources.warnings, [WidgetId::Projects, WidgetId::Calendars]);
        assert!(sources.calendar_colors.is_empty() && sources.project_repos.is_empty());
        assert_eq!(sources.attention_colors["Example"], "#fff");
    }

    #[test]
    fn widget_registry_keeps_order_and_filters() {
        let config: HomeConfig = toml::from_str(
            r#"
            widgets = [{id="recent-notes", filters=["0-Inbox"]}, {id="attention"}]
        "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.widgets[0].id, WidgetId::RecentNotes);
        assert_eq!(config.widgets[0].filters, ["0-Inbox"]);
        assert_eq!(config.widgets[1].id, WidgetId::Attention);
    }

    #[test]
    fn widget_registry_refuses_unknown_reserved_and_duplicate_ids() {
        let error = toml::from_str::<HomeConfig>(r#"widgets = [{id="other"}]"#).unwrap_err();
        assert!(error.to_string().contains("unknown variant `other`"));
        for widget in ["system-lines", "attention"] {
            let config: HomeConfig = toml::from_str(&format!(
                "widgets = [{{id=\"attention\"}}, {{id=\"{widget}\"}}]"
            ))
            .unwrap();
            assert!(config.validate().unwrap_err().to_string().contains(
                if widget == "attention" {
                    "duplicate widget"
                } else {
                    "reserved"
                }
            ));
        }
    }
}
