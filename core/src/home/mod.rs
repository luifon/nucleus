//! Shared read models for the operator's Home views.
mod calendar;
mod queue;
pub use queue::{attention_home, attention_home_from, project_history, AttentionHome};
mod vault;

pub use calendar::{
    calendar, Calendar, CalendarPeriod, CalendarProblem, CalendarSource, CalendarState, Reply,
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
    /// A delivered full view `calendar.json` (ADR-054); read in place of
    /// the app when both are set.
    pub calendar_file: Option<PathBuf>,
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
    /// Settings that are valid but have no effect, named for the widget.
    pub notes: Vec<SettingNote>,
}

/// A setting that is ignored, with the text that names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct SettingNote {
    pub widget: WidgetId,
    pub text: String,
}

impl Sources {
    pub fn from_env() -> Self {
        Self::from_settings(|key| std::env::var(key).ok())
    }

    /// The sources from settings read by `get` (`from_env` reads the
    /// environment); public so a route test can drive it without one.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>) -> Self {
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
        let calendar_app =
            setting("NUCLEUS_HOME_CALENDAR_APP").map(|value| crate::config::expand_home(&value));
        let calendar_file =
            setting("NUCLEUS_HOME_CALENDAR_FILE").map(|value| crate::config::expand_home(&value));
        let mut notes = Vec::new();
        // ADR-054: the setting names the full view's calendar.json. Another
        // file is not read; the file source stays chosen and answers state
        // `none` (`calendar::read_file` checks the name again).
        if calendar_file
            .as_deref()
            .is_some_and(|file| !calendar::is_calendar_file(file))
        {
            tracing::warn!(
                setting = "NUCLEUS_HOME_CALENDAR_FILE",
                "not read: the file name must be calendar.json"
            );
            notes.push(SettingNote {
                widget: WidgetId::Calendars,
                text: "NUCLEUS_HOME_CALENDAR_FILE is not read: it must name a file called \
                       calendar.json, so no calendar is shown."
                    .into(),
            });
        }
        if calendar_app.is_some() && calendar_file.is_some() {
            tracing::warn!(
                setting = "NUCLEUS_HOME_CALENDAR_APP",
                "ignored: NUCLEUS_HOME_CALENDAR_FILE is set"
            );
            notes.push(SettingNote {
                widget: WidgetId::Calendars,
                text: "NUCLEUS_HOME_CALENDAR_APP is ignored: NUCLEUS_HOME_CALENDAR_FILE is set, \
                       and the calendar is read from that file."
                    .into(),
            });
        }
        Self {
            calendar_app,
            calendar_file,
            notes,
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
    fn calendar_file_setting_wins_over_the_app_with_one_note() {
        let both = Sources::from_settings(|key| match key {
            "NUCLEUS_HOME_CALENDAR_APP" => Some("/example/Reader.app".into()),
            "NUCLEUS_HOME_CALENDAR_FILE" => Some("/example/full/calendar.json".into()),
            _ => None,
        });
        assert_eq!(
            both.calendar_file.as_deref(),
            Some(std::path::Path::new("/example/full/calendar.json"))
        );
        assert_eq!(both.notes.len(), 1);
        assert_eq!(both.notes[0].widget, WidgetId::Calendars);
        assert!(both.notes[0].text.contains("NUCLEUS_HOME_CALENDAR_APP is ignored"));
        assert!(both.warnings.is_empty());

        let app = Sources::from_settings(|key| {
            (key == "NUCLEUS_HOME_CALENDAR_APP").then(|| "/example/Reader.app".into())
        });
        assert!(app.calendar_file.is_none() && app.notes.is_empty());
        assert_eq!(
            app.calendar_app.as_deref(),
            Some(std::path::Path::new("/example/Reader.app"))
        );
    }

    #[test]
    fn a_calendar_file_setting_with_another_name_gets_a_note() {
        for value in ["/example/full/other.json", "/example/full/", "/example/full/calendar.json.tmp"] {
            let sources = Sources::from_settings(|key| {
                (key == "NUCLEUS_HOME_CALENDAR_FILE").then(|| value.into())
            });
            // The file source stays chosen (it answers state none).
            assert!(sources.calendar_file.is_some(), "{value}");
            assert_eq!(sources.notes.len(), 1, "{value}");
            assert_eq!(sources.notes[0].widget, WidgetId::Calendars);
            assert!(sources.notes[0].text.contains("must name a file called calendar.json"));
            assert!(sources.warnings.is_empty());
        }
        // With the app set too, the app is still ignored: two notes.
        let both = Sources::from_settings(|key| match key {
            "NUCLEUS_HOME_CALENDAR_APP" => Some("/example/Reader.app".into()),
            "NUCLEUS_HOME_CALENDAR_FILE" => Some("/example/full/other.json".into()),
            _ => None,
        });
        assert_eq!(both.notes.len(), 2);
        // The right name gets no note.
        let right = Sources::from_settings(|key| {
            (key == "NUCLEUS_HOME_CALENDAR_FILE").then(|| "/example/full/calendar.json".into())
        });
        assert!(right.notes.is_empty());
    }

    #[test]
    fn widget_registry_keeps_order_and_filters() {
        let config: HomeConfig = toml::from_str(
            r#"
            widgets = [{id="recent-notes", filters=["5-Resources"]}, {id="attention"}]
        "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.widgets[0].id, WidgetId::RecentNotes);
        assert_eq!(config.widgets[0].filters, ["5-Resources"]);
        assert_eq!(config.widgets[1].id, WidgetId::Attention);
    }

    #[test]
    fn widget_registry_refuses_unknown_and_duplicate_ids() {
        // `system-lines` was a reserved id until ADR-052's tenth round; a
        // file that still names it is refused as an unknown id.
        for widget in ["other", "system-lines"] {
            let error = toml::from_str::<HomeConfig>(&format!(
                "widgets = [{{id=\"attention\"}}, {{id=\"{widget}\"}}]"
            ))
            .unwrap_err();
            assert!(error.to_string().contains(&format!("unknown variant `{widget}`")), "{error}");
        }
        let config: HomeConfig =
            toml::from_str(r#"widgets = [{id="attention"}, {id="attention"}]"#).unwrap();
        assert!(config.validate().unwrap_err().to_string().contains("duplicate widget"));
    }
}
