use super::{HomeConfig, Sources, WidgetId};
use crate::vault::{access, exclude::Exclusions, fsx, note, scan};
use anyhow::{Context, Result};
use chrono::{DateTime, Days, NaiveDate, TimeDelta, Utc};
use serde::Serialize;
use serde_yaml::Value;
use std::path::Path;
use ts_rs::TS;
use unicode_normalization::UnicodeNormalization;

#[derive(Serialize, TS)]
#[ts(export)]
pub struct HomeNote {
    pub title: String,
    pub path: String,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct HomeProject {
    pub note: HomeNote,
    #[ts(type = "string")]
    pub activity: DateTime<Utc>,
    pub evidence: String,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct HomeArea {
    pub title: String,
    pub note: Option<HomeNote>,
    /// Folder-only shortcut for an area whose notes are excluded.
    pub folder: Option<String>,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct WellbeingPoint {
    pub date: String,
    pub ratings: [Option<f64>; 3],
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct VaultHome {
    pub vault_name: String,
    pub home_note: Option<HomeNote>,
    pub study_note: Option<HomeNote>,
    pub wellbeing_note: Option<HomeNote>,
    pub projects: Vec<HomeProject>,
    pub areas: Vec<HomeArea>,
    pub recent: Vec<HomeNote>,
    pub wellbeing_start: String,
    pub wellbeing: Vec<WellbeingPoint>,
}

fn metadata(text: &str) -> Value {
    note::split_frontmatter(text)
        .0
        .and_then(|yaml| serde_yaml::from_str(yaml).ok())
        .unwrap_or_default()
}

fn stem(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".md")
}

fn title(path: &str, frontmatter: &Value) -> String {
    frontmatter["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| stem(path).replace(['-', '_'], " "))
}

fn public_metadata(
    walk: &scan::Walk,
    exclusions: &Exclusions,
    file: &scan::VaultFile,
) -> Option<Value> {
    let text = walk.read_note(file).ok()??;
    (!exclusions.content_excluded(&text)).then(|| metadata(&text))
}

fn visible_path(path: &str) -> bool {
    path.split('/').all(|part| !part.starts_with(['_', '.']))
}

fn direct_hub<'a>(
    files: &'a [&scan::VaultFile],
    folder: &str,
    names: &[&str],
    generic: &[&str],
) -> impl Iterator<Item = &'a scan::VaultFile> + 'a {
    let prefix = format!("{folder}/");
    let names = names
        .iter()
        .chain(generic)
        .map(|name| name.to_lowercase())
        .collect::<Vec<_>>();
    // A folder's list note may carry a name of its own, named after the folder and ending in
    // "index" (the vault's naming rule of 2026-12-10; `crate::vault::list_note::is_list_note_of`).
    // It counts after every exact name. `Stock index.md` in the folder `Alpha` is not one.
    let list_note = {
        let prefix = prefix.clone();
        let folder_name = folder.rsplit('/').next().unwrap_or(folder).to_owned();
        files.iter().copied().filter(move |file| {
            file.rel.strip_prefix(&prefix).is_some_and(|rel| {
                !rel.contains('/') && crate::vault::list_note::is_list_note_of(&folder_name, rel)
            })
        })
    };
    names
        .into_iter()
        .flat_map(move |name| {
            let prefix = prefix.clone();
            files.iter().copied().filter(move |file| {
                file.rel
                    .strip_prefix(&prefix)
                    .is_some_and(|rel| !rel.contains('/'))
                    && stem(&file.rel).to_lowercase() == name
            })
        })
        .chain(list_note)
}

fn folder_names(walk: &scan::Walk, bucket: &str) -> Vec<String> {
    let Ok(entries) = walk.root.open_dir(Path::new(bucket)).and_then(fsx::list) else {
        return Vec::new();
    };
    let mut names: Vec<_> = entries
        .into_iter()
        .filter_map(|(name, info)| {
            let name = name.to_str()?.nfc().collect::<String>();
            (info.kind == fsx::Kind::Dir && !name.starts_with('.')).then_some(name)
        })
        .collect();
    names.sort_by_cached_key(|name| name.to_lowercase());
    names
}

pub async fn vault_home(
    root: &Path,
    workspace: &Path,
    sources: &Sources,
    config: &HomeConfig,
    now: DateTime<Utc>,
    today: NaiveDate,
) -> Result<VaultHome> {
    let root = root.to_owned();
    let workspace = workspace.to_owned();
    let config = config.clone();
    let sources = sources.clone();
    let (mut data, repos) = tokio::task::spawn_blocking(move || {
        read_vault(&root, &workspace, &sources, &config, today)
    })
    .await??;
    let mut repos = repos
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
    for project in &mut data.projects {
        if let Some(repo) = repos.remove(&project.note.path) {
            if let Some((at, summary)) = latest_commit(&repo)
                .await
                .context("refreshing project repository activity")?
            {
                if at > project.activity {
                    project.activity = at;
                    project.evidence = format!("Repo · {summary}");
                }
            }
        }
    }
    data.projects
        .retain(|project| project.activity >= now - TimeDelta::days(14));
    data.projects
        .sort_by_key(|project| std::cmp::Reverse(project.activity));
    Ok(data)
}

async fn latest_commit(repo: &Path) -> Result<Option<(DateTime<Utc>, String)>> {
    async fn git(repo: &Path, args: &[&str]) -> Result<(std::process::ExitStatus, Vec<u8>)> {
        let mut cmd = tokio::process::Command::new("/usr/bin/git");
        cmd.arg("--git-dir").arg(repo.join(".git")).args(args);
        super::command_status(&mut cmd, std::time::Duration::from_secs(10)).await
    }
    // An explicit git directory handles worktree gitfiles and refuses to
    // discover an enclosing checkout if this mapping has lost its repository.
    let (status, bytes) = git(repo, &["log", "-1", "--format=%ct%n%s", "HEAD", "--"]).await?;
    if !status.success() {
        let (symbolic, head) = git(repo, &["symbolic-ref", "--quiet", "HEAD"]).await?;
        if symbolic.success() {
            let head = std::str::from_utf8(&head)?.trim();
            let (reference, _) = git(repo, &["show-ref", "--exists", head]).await?;
            if reference.code() == Some(2) {
                return Ok(None);
            }
        }
        anyhow::bail!("project repository could not read its head commit");
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    let seconds = lines.next().context("missing commit timestamp")?;
    let summary = lines.next().unwrap_or_default();
    let at = DateTime::from_timestamp(seconds.parse()?, 0).context("invalid commit timestamp")?;
    Ok(Some((at, summary.to_owned())))
}

type ProjectRepos = Vec<(String, std::path::PathBuf)>;

fn read_vault(
    root: &Path,
    workspace: &Path,
    sources: &Sources,
    config: &HomeConfig,
    today: NaiveDate,
) -> Result<(VaultHome, ProjectRepos)> {
    let exclusions = Exclusions::load(workspace)?;
    let open = |path: &str| {
        access::open_note(root, &exclusions, path)
            .ok()
            .map(|note| HomeNote {
                title: title(path, &metadata(&note.text)),
                path: path.to_owned(),
            })
    };
    let start = today
        .checked_sub_days(Days::new(29))
        .unwrap_or(today)
        .to_string();
    let end = today.to_string();
    let mut data = VaultHome {
        vault_name: root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        home_note: open("Home.md"),
        study_note: sources
            .study_note
            .as_deref()
            .filter(|_| config.has(WidgetId::StudyProgress))
            .and_then(open),
        wellbeing_note: sources
            .wellbeing_note
            .as_deref()
            .filter(|_| config.has(WidgetId::Wellbeing))
            .and_then(open),
        projects: vec![],
        areas: vec![],
        recent: vec![],
        wellbeing_start: start.clone(),
        wellbeing: vec![],
    };
    let mut repos = Vec::new();
    if ![
        WidgetId::Projects,
        WidgetId::Areas,
        WidgetId::RecentNotes,
        WidgetId::Wellbeing,
    ]
    .into_iter()
    .any(|id| config.has(id))
    {
        return Ok((data, repos));
    }
    let walk = scan::walk(root, &exclusions)?;
    let files: Vec<_> = walk
        .files
        .iter()
        .filter(|file| file.is_markdown())
        .collect();
    for widget in &config.widgets {
        let includes = |name: &str| {
            widget.filters.is_empty()
                || widget
                    .filters
                    .iter()
                    .any(|value| value.nfc().eq(name.chars()))
        };
        match widget.id {
            WidgetId::Projects => {
                // A project is `3-Projects/<group>/<project>` (ADR-055).
                for (group, name) in folder_names(&walk, "3-Projects")
                    .into_iter()
                    .flat_map(|group| {
                        folder_names(&walk, &format!("3-Projects/{group}"))
                            .into_iter()
                            .map(move |name| (group.clone(), name))
                    })
                    .filter(|(_, name)| includes(name))
                {
                    let folder = format!("3-Projects/{group}/{name}");
                    if exclusions.path_excluded(&folder) {
                        continue;
                    }
                    let prefix = format!("{folder}/");
                    let project_files: Vec<_> = files
                        .iter()
                        .copied()
                        .filter(|file| file.rel.strip_prefix(&prefix).is_some_and(visible_path))
                        .collect();
                    let Some((hub, frontmatter)) =
                        direct_hub(&project_files, &folder, &[&name], &["index", "readme"])
                            .find_map(|hub| {
                                public_metadata(&walk, &exclusions, hub).map(|fm| (hub, fm))
                            })
                    else {
                        continue;
                    };
                    let mut newest = project_files.clone();
                    newest.sort_by_key(|file| std::cmp::Reverse(file.mtime_ns));
                    let (latest, fm) = newest
                        .into_iter()
                        .find_map(|file| {
                            public_metadata(&walk, &exclusions, file).map(|fm| (file, fm))
                        })
                        .unwrap_or((hub, frontmatter.clone()));
                    let Some(activity) = DateTime::from_timestamp_millis(
                        (latest.mtime_ns.div_euclid(1_000_000)) as i64,
                    ) else {
                        continue;
                    };
                    if let Some((_, repo)) = sources
                        .project_repos
                        .iter()
                        .find(|(key, _)| key.nfc().eq(name.chars()))
                    {
                        let repo = crate::config::expand_home(&repo.to_string_lossy());
                        repos.push((hub.rel.clone(), repo));
                    }
                    data.projects.push(HomeProject {
                        note: HomeNote {
                            // A list note of the folder (`index`, `README`, a
                            // name after the folder ending in `index`) is
                            // shown with its folder's name.
                            title: if crate::vault::list_note::is_list_note_of(
                                &name,
                                hub.rel.rsplit('/').next().unwrap_or(&hub.rel),
                            ) {
                                name.replace('-', " ")
                            } else {
                                title(&hub.rel, &frontmatter)
                            },
                            path: hub.rel.clone(),
                        },
                        activity,
                        evidence: format!("Vault · {}", title(&latest.rel, &fm)),
                    });
                }
            }
            WidgetId::Areas => {
                for name in folder_names(&walk, "4-Areas")
                    .into_iter()
                    .filter(|name| includes(name))
                {
                    let folder = format!("4-Areas/{name}");
                    let label = name.replace('-', " ");
                    if exclusions.path_excluded(&folder) {
                        data.areas.push(HomeArea {
                            title: label,
                            note: None,
                            folder: Some(folder),
                        });
                        continue;
                    }
                    let hub = direct_hub(
                        &files,
                        &folder,
                        &[&name, &format!("{name}-overview")],
                        &["index", "readme", "overview"],
                    )
                    .find_map(|file| {
                        public_metadata(&walk, &exclusions, file).map(|_| HomeNote {
                            path: file.rel.clone(),
                            title: name.replace('-', " "),
                        })
                    });
                    data.areas.push(HomeArea {
                        title: label,
                        note: hub,
                        folder: None,
                    });
                }
            }
            WidgetId::RecentNotes => {
                let mut recent: Vec<_> = files
                    .iter()
                    .copied()
                    .filter(|file| {
                        let bucket = crate::vault::bucket_of(&file.rel);
                        matches!(bucket.as_bytes(), [b'1'..=b'6', b'-', ..])
                            && includes(bucket)
                            && visible_path(&file.rel)
                            && !file.rel.split('/').any(|part| {
                                config
                                    .recent_exclude_folders
                                    .iter()
                                    .any(|excluded| part.eq_ignore_ascii_case(excluded))
                            })
                    })
                    .collect();
                recent.sort_by_key(|file| std::cmp::Reverse(file.mtime_ns));
                data.recent = recent
                    .into_iter()
                    .filter_map(|file| {
                        let fm = public_metadata(&walk, &exclusions, file)?;
                        Some(HomeNote {
                            title: title(&file.rel, &fm),
                            path: file.rel.clone(),
                        })
                    })
                    .take(18)
                    .collect();
            }
            WidgetId::Wellbeing => {
                let Some(dir) = sources.wellbeing_dir.as_deref() else {
                    continue;
                };
                let prefix = format!("{}/", dir.trim_end_matches('/'));
                for file in &files {
                    let Some(date) = file
                        .rel
                        .strip_prefix(&prefix)
                        .and_then(|path| path.strip_suffix(".md"))
                    else {
                        continue;
                    };
                    if date.len() != 10
                        || date < start.as_str()
                        || date > end.as_str()
                        || NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
                    {
                        continue;
                    }
                    let Some(fm) = public_metadata(&walk, &exclusions, file) else {
                        continue;
                    };
                    let ratings = ["mental", "physical", "spiritual"].map(|name| {
                        fm[name]
                            .as_f64()
                            .filter(|value| (1.0..=5.0).contains(value))
                    });
                    if ratings.iter().any(Option::is_some) {
                        data.wellbeing.push(WellbeingPoint {
                            date: date.to_owned(),
                            ratings,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    Ok((data, repos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::HomeWidget;

    #[tokio::test]
    async fn recent_notes_leave_out_configured_folders() {
        let vault = tempfile::tempdir().unwrap();
        for path in ["5-Resources/kept.md", "5-Resources/Private/hidden.md", "4-Areas/Example/private/deep.md"] {
            let file = vault.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "An example note.").unwrap();
        }
        let today = NaiveDate::from_ymd_opt(2030, 1, 4).unwrap();
        let config = HomeConfig {
            widgets: vec![HomeWidget { id: WidgetId::RecentNotes, filters: vec![] }],
            recent_exclude_folders: vec!["private".into()],
        };
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &config,
            today.and_hms_opt(12, 0, 0).unwrap().and_utc(),
            today,
        )
        .await
        .unwrap();
        let paths: Vec<_> = data.recent.iter().map(|note| note.path.as_str()).collect();
        assert_eq!(paths, ["5-Resources/kept.md"]);
    }

    /// ADR-054: the delivered calendar lives in the vault's hidden
    /// `.calendar` folder. The vault walk skips dot names, so neither the
    /// index walk nor the recent-notes list ever sees those files.
    #[tokio::test]
    async fn the_hidden_calendar_folder_is_neither_walked_nor_a_recent_note() {
        let vault = tempfile::tempdir().unwrap();
        // A Markdown note in a numbered bucket inside the hidden folder. The
        // walk assertion fails if the hidden folder is walked; the
        // recent-notes list would also leave this note out by its own
        // filters (top-level bucket, no dot parts), so it is a second guard.
        for path in [
            "5-Resources/ordinary.md",
            ".calendar/full/calendar.json",
            ".calendar/busy/calendar.json",
            ".calendar/5-Resources/note.md",
        ] {
            let file = vault.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "{\"version\":1}").unwrap();
        }
        let walk = scan::walk(vault.path(), &Exclusions::new(&[], "").unwrap()).unwrap();
        let walked: Vec<_> = walk.files.iter().map(|file| file.rel.as_str()).collect();
        assert_eq!(walked, ["5-Resources/ordinary.md"]);
        let today = NaiveDate::from_ymd_opt(2030, 1, 4).unwrap();
        let config = HomeConfig {
            widgets: vec![HomeWidget { id: WidgetId::RecentNotes, filters: vec![] }],
            recent_exclude_folders: vec![],
        };
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &config,
            today.and_hms_opt(12, 0, 0).unwrap().and_utc(),
            today,
        )
        .await
        .unwrap();
        let paths: Vec<_> = data.recent.iter().map(|note| note.path.as_str()).collect();
        assert_eq!(paths, ["5-Resources/ordinary.md"]);
    }

    #[tokio::test]
    async fn area_links_resolve_when_the_folder_name_is_decomposed() {
        let vault = tempfile::tempdir().unwrap();
        let folder = vault.path().join("4-Areas/Cafe\u{301}");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("overview.md"), "An example area.").unwrap();
        let today = NaiveDate::from_ymd_opt(2030, 1, 4).unwrap();
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &HomeConfig {
                widgets: vec![HomeWidget {
                    id: WidgetId::Areas,
                    filters: vec!["Cafe\u{301}".into()],
                }],
                recent_exclude_folders: vec![],
            },
            today.and_hms_opt(12, 0, 0).unwrap().and_utc(),
            today,
        )
        .await
        .unwrap();
        assert_eq!(data.areas.len(), 1);
        assert_eq!(
            data.areas[0].note.as_ref().unwrap().path,
            "4-Areas/Café/overview.md"
        );
    }

    #[tokio::test]
    async fn a_list_note_named_after_its_folder_is_the_hub() {
        let vault = tempfile::tempdir().unwrap();
        let area = vault.path().join("4-Areas/Sample");
        std::fs::create_dir_all(&area).unwrap();
        std::fs::write(area.join("Sample area index.md"), "An example area.").unwrap();
        std::fs::write(area.join("other.md"), "Another note.").unwrap();
        let today = NaiveDate::from_ymd_opt(2030, 1, 4).unwrap();
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &HomeConfig {
                widgets: vec![HomeWidget {
                    id: WidgetId::Areas,
                    filters: vec!["Sample".into()],
                }],
                recent_exclude_folders: vec![],
            },
            today.and_hms_opt(12, 0, 0).unwrap().and_utc(),
            today,
        )
        .await
        .unwrap();
        assert_eq!(data.areas.len(), 1);
        assert_eq!(
            data.areas[0].note.as_ref().unwrap().path,
            "4-Areas/Sample/Sample area index.md"
        );
        assert_eq!(data.areas[0].note.as_ref().unwrap().title, "Sample");
    }

    /// Only a list note of the project's own folder is its hub: a note
    /// whose name ends in "index" without the folder's words is not.
    #[tokio::test]
    async fn a_note_ending_in_index_without_the_folders_words_is_not_the_hub() {
        let vault = tempfile::tempdir().unwrap();
        for (folder, hub) in [("Alpha", "Stock index.md"), ("Beta-App", "App Beta project index.md")] {
            let project = vault.path().join("3-Projects/Products").join(folder);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join(hub), "A note.").unwrap();
        }
        let now = Utc::now();
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &HomeConfig {
                widgets: vec![HomeWidget {
                    id: WidgetId::Projects,
                    filters: vec![],
                }],
                recent_exclude_folders: vec![],
            },
            now,
            now.date_naive(),
        )
        .await
        .unwrap();
        let titles: Vec<_> = data
            .projects
            .iter()
            .map(|p| (p.note.path.as_str(), p.note.title.as_str()))
            .collect();
        assert_eq!(titles, [("3-Projects/Products/Beta-App/App Beta project index.md", "Beta App")]);
    }

    /// ADR-055: a project is two levels below `3-Projects`. A group's own
    /// list note, a note directly in `3-Projects` and a folder inside a
    /// project are no projects. The filter names the project folder.
    #[tokio::test]
    async fn projects_are_read_from_every_group() {
        let vault = tempfile::tempdir().unwrap();
        for path in [
            "3-Projects/Projects index.md",
            "3-Projects/Contracts/Contracts index.md",
            "3-Projects/Contracts/Alpha/Alpha index.md",
            "3-Projects/Contracts/Alpha/hiring/hiring index.md",
            "3-Projects/Personal/Beta/Beta.md",
            "3-Projects/Products/Gamma/Gamma.md",
        ] {
            let file = vault.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "A note.").unwrap();
        }
        let now = Utc::now();
        for (filters, expected) in [
            (
                vec![],
                vec![
                    "3-Projects/Contracts/Alpha/Alpha index.md",
                    "3-Projects/Personal/Beta/Beta.md",
                    "3-Projects/Products/Gamma/Gamma.md",
                ],
            ),
            (vec!["Beta".to_owned()], vec!["3-Projects/Personal/Beta/Beta.md"]),
            (vec!["Contracts".to_owned()], vec![]),
        ] {
            let config = HomeConfig {
                widgets: vec![HomeWidget { id: WidgetId::Projects, filters }],
                recent_exclude_folders: vec![],
            };
            let data = vault_home(vault.path(), vault.path(), &Sources::default(), &config, now, now.date_naive())
                .await
                .unwrap();
            let mut paths: Vec<_> = data.projects.iter().map(|p| p.note.path.as_str()).collect();
            paths.sort();
            assert_eq!(paths, expected);
        }
    }

    /// ADR-055: the accounts area is a folder-only shortcut, like the
    /// homelab area, and its notes are not recent notes.
    #[tokio::test]
    async fn the_accounts_area_shows_no_note() {
        let vault = tempfile::tempdir().unwrap();
        let area = vault.path().join("4-Areas/Accounts");
        std::fs::create_dir_all(&area).unwrap();
        std::fs::write(area.join("Accounts index.md"), "An example.").unwrap();
        std::fs::write(area.join("Example account.md"), "An example.").unwrap();
        let config = HomeConfig {
            widgets: [WidgetId::Areas, WidgetId::RecentNotes]
                .map(|id| HomeWidget { id, filters: vec![] })
                .into(),
            recent_exclude_folders: vec![],
        };
        let now = Utc::now();
        let data = vault_home(vault.path(), vault.path(), &Sources::default(), &config, now, now.date_naive())
            .await
            .unwrap();
        assert_eq!(data.areas.len(), 1);
        assert!(data.areas[0].note.is_none());
        assert_eq!(data.areas[0].folder.as_deref(), Some("4-Areas/Accounts"));
        assert!(data.recent.is_empty());
    }

    /// A project hub named `<words> index.md` is shown with its folder's
    /// name, as a hub named `index.md` is; other hubs keep their own title.
    #[tokio::test]
    async fn a_project_list_note_is_shown_with_its_folders_name() {
        let vault = tempfile::tempdir().unwrap();
        for (folder, hub, text) in [
            ("Sample-App", "Sample App index.md", "---\ntitle: Not this\n---\nA project."),
            ("Old-Style", "index.md", "A project."),
            ("Named", "Named.md", "---\ntitle: Its own title\n---\nA project."),
        ] {
            let project = vault.path().join("3-Projects/Products").join(folder);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join(hub), text).unwrap();
        }
        // The notes were just written; the widget shows projects active in
        // the last 14 days.
        let now = Utc::now();
        let data = vault_home(
            vault.path(),
            vault.path(),
            &Sources::default(),
            &HomeConfig {
                widgets: vec![HomeWidget {
                    id: WidgetId::Projects,
                    filters: vec![],
                }],
                recent_exclude_folders: vec![],
            },
            now,
            now.date_naive(),
        )
        .await
        .unwrap();
        let mut titles: Vec<_> = data
            .projects
            .iter()
            .map(|p| (p.note.path.as_str(), p.note.title.as_str()))
            .collect();
        titles.sort();
        assert_eq!(
            titles,
            [
                ("3-Projects/Products/Named/Named.md", "Its own title"),
                ("3-Projects/Products/Old-Style/index.md", "Old Style"),
                ("3-Projects/Products/Sample-App/Sample App index.md", "Sample App"),
            ]
        );
    }

    #[tokio::test]
    async fn project_evidence_uses_the_newer_of_the_commit_and_note() {
        use std::{
            fs::{File, FileTimes},
            time::{Duration, SystemTime},
        };
        let vault = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let project = vault.path().join("3-Projects/Personal/Sample");
        std::fs::create_dir_all(&project).unwrap();
        let hub = File::create(project.join("index.md")).unwrap();
        let update_mtime = |offset_ms| {
            let date = DateTime::parse_from_rfc3339("2030-01-03T12:00:00Z").unwrap();
            let millis = (date.timestamp_millis() + offset_ms) as u64;
            hub.set_times(
                FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(millis)),
            )
            .unwrap();
        };
        let git = |args: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .arg("-C")
                .arg(repo.path())
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Example",
                    "-c",
                    "user.email=example",
                ])
                .env("GIT_AUTHOR_DATE", "2030-01-03T12:00:00Z")
                .env("GIT_COMMITTER_DATE", "2030-01-03T12:00:00Z")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        assert!(latest_commit(repo.path()).await.unwrap().is_none());
        git(&["commit", "--allow-empty", "-m", "Sample change"]);
        let sources = Sources {
            project_repos: [("Sample".into(), repo.path().to_owned())].into(),
            ..Default::default()
        };
        let config = HomeConfig {
            widgets: vec![HomeWidget {
                id: WidgetId::Projects,
                filters: vec![],
            }],
            recent_exclude_folders: vec![],
        };
        let today = NaiveDate::from_ymd_opt(2030, 1, 4).unwrap();
        let now = today.and_hms_opt(12, 0, 0).unwrap().and_utc();
        let read = || vault_home(vault.path(), vault.path(), &sources, &config, now, today);
        update_mtime(-1);
        assert_eq!(
            read().await.unwrap().projects[0].evidence,
            "Repo · Sample change"
        );
        update_mtime(1);
        assert_eq!(read().await.unwrap().projects[0].evidence, "Vault · index");
        let inner = repo.path().join("mapped");
        std::fs::create_dir(&inner).unwrap();
        let sources = Sources {
            project_repos: [("Sample".into(), inner)].into(),
            ..Default::default()
        };
        let error = vault_home(vault.path(), vault.path(), &sources, &config, now, today)
            .await
            .err()
            .expect("a broken mapping must fail the refresh");
        assert!(error
            .to_string()
            .contains("refreshing project repository activity"));
    }
}
