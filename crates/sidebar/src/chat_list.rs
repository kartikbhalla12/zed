use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use acp_thread::{AgentSessionInfo, AgentSessionList, AgentSessionListRequest};
use agent_client_protocol::v2::schema as acp;
use agent_ui::ThreadId;
use anyhow::Result;
use chrono::{DateTime, Datelike as _, NaiveDate, TimeZone, Utc};
use gpui::{AsyncApp, Instant, SharedString, Task};
use project::AgentId;
use ui::{AgentThreadStatus, ChatStatus};
use util::paths::SanitizedPath;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Agents choose the page size, so both the pages and the sessions need a limit.
const MAX_PAGES: usize = 5;
const MAX_SESSIONS_PER_FOLDER: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DateGroup {
    Today,
    Yesterday,
    LastWeek,
    Older,
}

impl DateGroup {
    pub(crate) fn from_dates(today: NaiveDate, date: NaiveDate) -> Self {
        match today.signed_duration_since(date).num_days() {
            // A clock that is slightly ahead must not put a new chat in "Older".
            ..=0 => Self::Today,
            1 => Self::Yesterday,
            2..=7 => Self::LastWeek,
            _ => Self::Older,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Yesterday => "Yesterday",
            Self::LastWeek => "Last week",
            Self::Older => "Older",
        }
    }
}

/// Returns the group to show as a heading above each row, for rows that are sorted
/// newest first. A row without a date starts a new project, whose headings start over.
pub(crate) fn date_headings(
    dates: impl IntoIterator<Item = Option<NaiveDate>>,
    today: NaiveDate,
) -> Vec<Option<DateGroup>> {
    let mut previous = None;
    dates
        .into_iter()
        .map(|date| {
            let group = date.map(|date| DateGroup::from_dates(today, date));
            let heading = group.filter(|group| previous != Some(*group));
            previous = group;
            heading
        })
        .collect()
}

pub(crate) fn chat_timestamp<Tz: TimeZone>(
    time: DateTime<Utc>,
    now: DateTime<Utc>,
    timezone: &Tz,
) -> SharedString {
    let elapsed = now.signed_duration_since(time);
    if elapsed.num_minutes() < 1 {
        return "now".into();
    }
    if elapsed.num_hours() < 1 {
        return format!("{}m", elapsed.num_minutes()).into();
    }
    if elapsed.num_days() < 1 {
        return format!("{}h", elapsed.num_hours()).into();
    }
    if elapsed.num_days() < 7 {
        return format!("{}d", elapsed.num_days()).into();
    }

    let date = time.with_timezone(timezone).date_naive();
    let format = if date.year() == now.with_timezone(timezone).year() {
        "%b %-d"
    } else {
        "%b %-d, %Y"
    };
    date.format(format).to_string().into()
}

/// How many chats of a project are in each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatCounts {
    pub(crate) waiting: usize,
    pub(crate) failed: usize,
    pub(crate) finished: usize,
    pub(crate) running: usize,
}

impl ChatCounts {
    pub(crate) fn add(&mut self, status: AgentThreadStatus) {
        match status {
            AgentThreadStatus::WaitingForConfirmation => self.waiting += 1,
            AgentThreadStatus::Error => self.failed += 1,
            AgentThreadStatus::Running => self.running += 1,
            AgentThreadStatus::Completed | AgentThreadStatus::Unconfirmed => {}
        }
    }

    pub(crate) fn most_urgent(self) -> Option<(ChatStatus, usize)> {
        [
            (ChatStatus::NeedsAnswer, self.waiting),
            (ChatStatus::Failed, self.failed),
            (ChatStatus::Finished, self.finished),
            (ChatStatus::Working, self.running),
        ]
        .into_iter()
        .find(|(_, count)| *count > 0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ListingKey {
    pub(crate) agent_id: AgentId,
    pub(crate) folder: PathBuf,
}

struct Listing {
    requested_at: Option<Instant>,
    sessions: Vec<AgentSessionInfo>,
    _task: Task<()>,
}

/// Sessions that Kade has a record of or has open, so they are not terminal chats.
#[derive(Default)]
pub(crate) struct KnownSessions {
    /// Two accounts are two agents, so a stored session belongs to one agent only.
    pub(crate) stored: HashSet<(AgentId, acp::SessionId)>,
    /// Includes sub-agents, and new chats that have no stored session yet.
    pub(crate) open: HashSet<acp::SessionId>,
}

impl KnownSessions {
    fn contains(&self, agent_id: &AgentId, session_id: &acp::SessionId) -> bool {
        self.open.contains(session_id)
            || self
                .stored
                .contains(&(agent_id.clone(), session_id.clone()))
    }
}

pub(crate) struct TerminalChat {
    pub(crate) thread_id: ThreadId,
    pub(crate) agent_id: AgentId,
    pub(crate) session: AgentSessionInfo,
}

/// The sessions that connected agents list for the open folders. They stay in memory:
/// a chat gets a stored record only when it is opened or archived.
#[derive(Default)]
pub(crate) struct TerminalChats {
    listings: HashMap<ListingKey, Listing>,
    /// Keeps a row's identity, and so its selection and scroll position, across refreshes.
    thread_ids: HashMap<(AgentId, acp::SessionId), ThreadId>,
}

impl TerminalChats {
    pub(crate) fn is_empty(&self) -> bool {
        self.listings
            .values()
            .all(|listing| listing.sessions.is_empty())
    }

    pub(crate) fn needs_refresh(&self, key: &ListingKey, now: Instant) -> bool {
        self.listings
            .get(key)
            .and_then(|listing| listing.requested_at)
            .is_none_or(|requested_at| {
                now.saturating_duration_since(requested_at) >= REFRESH_INTERVAL
            })
    }

    /// Replaces an earlier request that has not finished, so a stuck agent is retried.
    pub(crate) fn start_refresh(&mut self, key: ListingKey, now: Instant, task: Task<()>) {
        let listing = self.listings.entry(key).or_insert_with(|| Listing {
            requested_at: None,
            sessions: Vec::new(),
            _task: Task::ready(()),
        });
        listing.requested_at = Some(now);
        listing._task = task;
    }

    /// Returns whether the sessions changed.
    pub(crate) fn finish_refresh(
        &mut self,
        key: &ListingKey,
        sessions: Vec<AgentSessionInfo>,
    ) -> bool {
        let Some(listing) = self.listings.get_mut(key) else {
            return false;
        };
        if listing.sessions == sessions {
            return false;
        }
        for session in &sessions {
            self.thread_ids
                .entry((key.agent_id.clone(), session.session_id.clone()))
                .or_insert_with(ThreadId::new);
        }
        listing.sessions = sessions;
        true
    }

    pub(crate) fn refresh_soon(&mut self, agent_id: &AgentId) {
        for (key, listing) in &mut self.listings {
            if key.agent_id == *agent_id {
                listing.requested_at = None;
            }
        }
    }

    /// Returns whether any session was dropped.
    pub(crate) fn retain_agents(&mut self, agent_ids: &HashSet<AgentId>) -> bool {
        let mut dropped = false;
        self.listings.retain(|key, listing| {
            let retained = agent_ids.contains(&key.agent_id);
            dropped |= !retained && !listing.sessions.is_empty();
            retained
        });
        dropped
    }

    pub(crate) fn unopened_in_folder(
        &self,
        folder: &Path,
        known_sessions: &KnownSessions,
    ) -> Vec<TerminalChat> {
        self.listings
            .iter()
            .filter(|(key, _)| key.folder == folder)
            .flat_map(move |(key, listing)| {
                listing
                    .sessions
                    .iter()
                    .filter(move |session| {
                        !known_sessions.contains(&key.agent_id, &session.session_id)
                    })
                    .filter_map(move |session| {
                        let thread_id = self
                            .thread_ids
                            .get(&(key.agent_id.clone(), session.session_id.clone()))?;
                        Some(TerminalChat {
                            thread_id: *thread_id,
                            agent_id: key.agent_id.clone(),
                            session: session.clone(),
                        })
                    })
            })
            .collect()
    }
}

/// Keeps the newest sessions that ran in `folder`, without duplicates.
fn sessions_in_folder(sessions: Vec<AgentSessionInfo>, folder: &Path) -> Vec<AgentSessionInfo> {
    let mut seen_sessions = HashSet::new();
    let mut sessions = sessions
        .into_iter()
        .filter(|session| {
            session
                .work_dirs
                .as_ref()
                .and_then(|work_dirs| work_dirs.ordered_paths().next())
                .is_some_and(|working_directory| working_directory == folder)
        })
        .filter(|session| seen_sessions.insert(session.session_id.clone()))
        .collect::<Vec<_>>();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    sessions.truncate(MAX_SESSIONS_PER_FOLDER);
    sessions
}

fn real_folder(folder: PathBuf) -> PathBuf {
    match std::fs::canonicalize(&folder) {
        // Windows adds `\\?\` in front, which the paths that Claude records don't have.
        Ok(real_folder) => SanitizedPath::new(&real_folder).as_path().to_path_buf(),
        Err(_) => folder,
    }
}

pub(crate) async fn list_sessions(
    list: Rc<dyn AgentSessionList>,
    folder: PathBuf,
    cx: &mut AsyncApp,
) -> Result<Vec<AgentSessionInfo>> {
    // Claude records the real path of a folder that was opened through a symlink.
    let folder = cx
        .background_executor()
        .spawn(async move { real_folder(folder) })
        .await;
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let request = AgentSessionListRequest {
            cwd: Some(folder.clone()),
            cursor: cursor.clone(),
            meta: None,
        };
        let response = cx.update(|cx| list.list_sessions(request, cx)).await?;
        sessions.extend(response.sessions);
        match response.next_cursor {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
        if sessions.len() >= MAX_SESSIONS_PER_FOLDER {
            break;
        }
    }
    Ok(sessions_in_folder(sessions, &folder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use util::path_list::PathList;

    fn time(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0)
            .single()
            .expect("valid time")
    }

    fn session(id: &str, folder: &str, day: u32) -> AgentSessionInfo {
        AgentSessionInfo {
            work_dirs: Some(PathList::new(&[Path::new(folder)])),
            title: Some(id.to_string().into()),
            updated_at: Some(time(day, 12)),
            ..AgentSessionInfo::new(id.to_string())
        }
    }

    fn key(agent: &'static str) -> ListingKey {
        ListingKey {
            agent_id: AgentId::new(agent),
            folder: PathBuf::from("/project"),
        }
    }

    fn unopened(chats: &TerminalChats, known_sessions: &KnownSessions) -> Vec<(String, String)> {
        let mut rows = chats
            .unopened_in_folder(Path::new("/project"), known_sessions)
            .into_iter()
            .map(|chat| {
                (
                    chat.agent_id.to_string(),
                    chat.session.session_id.to_string(),
                )
            })
            .collect::<Vec<_>>();
        rows.sort();
        rows
    }

    #[test]
    fn test_date_groups() {
        let today = time(23, 0).date_naive();
        for (day, group) in [
            (24, DateGroup::Today),
            (23, DateGroup::Today),
            (22, DateGroup::Yesterday),
            (21, DateGroup::LastWeek),
            (16, DateGroup::LastWeek),
            (15, DateGroup::Older),
        ] {
            assert_eq!(
                DateGroup::from_dates(today, time(day, 0).date_naive()),
                group,
                "December {day}"
            );
        }
    }

    #[test]
    fn test_date_headings_start_over_for_each_project() {
        let today = time(23, 0).date_naive();
        let date = |day| Some(time(day, 0).date_naive());
        assert_eq!(
            date_headings(
                [None, date(23), date(23), date(22), None, date(22), date(1)],
                today
            ),
            vec![
                None,
                Some(DateGroup::Today),
                None,
                Some(DateGroup::Yesterday),
                None,
                Some(DateGroup::Yesterday),
                Some(DateGroup::Older),
            ]
        );
    }

    #[test]
    fn test_chat_timestamps() {
        let now = time(23, 12);
        for (time, expected) in [
            (now + chrono::TimeDelta::minutes(5), "now"),
            (now, "now"),
            (now - chrono::TimeDelta::minutes(5), "5m"),
            (time(23, 7), "5h"),
            (time(22, 7), "1d"),
            (time(16, 7), "Dec 16"),
            (time(23, 12) - chrono::TimeDelta::days(365), "Dec 23, 2025"),
        ] {
            assert_eq!(chat_timestamp(time, now, &Utc).as_ref(), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_real_folder_has_no_verbatim_prefix() {
        let folder = real_folder(std::env::temp_dir());
        assert!(folder.is_dir());
        assert!(!folder.to_string_lossy().starts_with(r"\\?\"), "{folder:?}");
    }

    #[test]
    fn test_sessions_in_folder() {
        let sessions = sessions_in_folder(
            vec![
                session("old", "/project", 1),
                session("elsewhere", "/other", 3),
                session("subfolder", "/project/src", 3),
                session("new", "/project", 2),
                session("old", "/project", 1),
                AgentSessionInfo::new("no-folder"),
            ],
            Path::new("/project"),
        );
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.session_id.to_string())
                .collect::<Vec<_>>(),
            vec!["new", "old"]
        );
    }

    #[test]
    fn test_unopened_chats_leave_out_known_sessions() {
        let now = Instant::now();
        let mut chats = TerminalChats::default();
        for agent in ["work", "personal"] {
            chats.start_refresh(key(agent), now, Task::ready(()));
        }
        assert!(chats.is_empty());
        assert!(chats.finish_refresh(
            &key("work"),
            vec![
                session("shared", "/project", 1),
                session("stored", "/project", 1),
                session("open", "/project", 1),
            ],
        ));
        assert!(chats.finish_refresh(&key("personal"), vec![session("shared", "/project", 1)]));

        let known_sessions = KnownSessions {
            stored: HashSet::from_iter([
                (AgentId::new("work"), acp::SessionId::new("stored")),
                (AgentId::new("work"), acp::SessionId::new("shared")),
            ]),
            open: HashSet::from_iter([acp::SessionId::new("open")]),
        };
        assert_eq!(
            unopened(&chats, &known_sessions),
            vec![("personal".to_string(), "shared".to_string())]
        );
        assert!(
            chats
                .unopened_in_folder(Path::new("/other"), &KnownSessions::default())
                .is_empty()
        );

        assert!(chats.retain_agents(&HashSet::from_iter([AgentId::new("work")])));
        assert_eq!(unopened(&chats, &known_sessions), Vec::new());
    }

    #[test]
    fn test_refreshing_keeps_row_identity_and_drops_missing_sessions() {
        let now = Instant::now();
        let mut chats = TerminalChats::default();
        assert!(chats.needs_refresh(&key("work"), now));
        chats.start_refresh(key("work"), now, Task::ready(()));
        assert!(!chats.needs_refresh(&key("work"), now));
        assert!(chats.needs_refresh(&key("work"), now + REFRESH_INTERVAL));

        let sessions = vec![
            session("kept", "/project", 2),
            session("deleted", "/project", 1),
        ];
        assert!(chats.finish_refresh(&key("work"), sessions.clone()));
        assert!(!chats.finish_refresh(&key("work"), sessions));
        let thread_id = |chats: &TerminalChats| {
            chats
                .unopened_in_folder(Path::new("/project"), &KnownSessions::default())
                .into_iter()
                .find(|chat| chat.session.session_id == acp::SessionId::new("kept"))
                .map(|chat| chat.thread_id)
        };
        let first_thread_id = thread_id(&chats);
        assert!(first_thread_id.is_some());

        assert!(chats.finish_refresh(&key("work"), vec![session("kept", "/project", 3)]));
        assert_eq!(thread_id(&chats), first_thread_id);
        assert_eq!(
            unopened(&chats, &KnownSessions::default()),
            vec![("work".to_string(), "kept".to_string())]
        );

        chats.refresh_soon(&AgentId::new("work"));
        assert!(chats.needs_refresh(&key("work"), now));
    }

    #[test]
    fn test_most_urgent_status() {
        let mut counts = ChatCounts::default();
        assert_eq!(counts.most_urgent(), None);
        counts.add(AgentThreadStatus::Completed);
        assert_eq!(counts.most_urgent(), None);
        counts.add(AgentThreadStatus::Running);
        counts.add(AgentThreadStatus::Running);
        assert_eq!(counts.most_urgent(), Some((ChatStatus::Working, 2)));
        counts.finished = 3;
        assert_eq!(counts.most_urgent(), Some((ChatStatus::Finished, 3)));
        counts.add(AgentThreadStatus::Error);
        assert_eq!(counts.most_urgent(), Some((ChatStatus::Failed, 1)));
        counts.add(AgentThreadStatus::WaitingForConfirmation);
        assert_eq!(counts.most_urgent(), Some((ChatStatus::NeedsAnswer, 1)));
    }
}
