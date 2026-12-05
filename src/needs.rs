//! `provenance needs`: the things only the user can settle.
//!
//! An agent that is stuck on a decision, or on something only the user can do
//! (access it lacks, a step outside its permissions), registers it here from
//! its own session. The user reads one list across every harness and app on
//! this machine, instead of visiting each window to find out which one waits.
//!
//! Items are machine-local, in `needs.json` beside the names registry, written
//! under a lock with atomic replacement. An agent can close only its own items;
//! the user, outside any recorded session, can close any.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::live::State;
use crate::render::{self, Style};
use crate::send::Sender;
use crate::sessions::Harness;

/// How long a closed item stays listed by `needs --all` before it is dropped.
const KEEP_CLOSED_DAYS: i64 = 14;

pub const TITLE_MAX: usize = 120;
pub const DETAIL_MAX: usize = 2000;
pub const OPTIONS_MAX: usize = 8;
pub const OPTION_MAX: usize = 200;

/// Why the user is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// The agent needs an answer: a clarification, or a choice between options.
    Decision,
    /// Only the user can do it: the agent lacks the access or permission.
    Action,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Decision => "decision",
            Kind::Action => "action",
        }
    }
}

/// Who closed an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Closer {
    Agent,
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    pub harness: Harness,
    pub session_id: String,
    /// Where the session ran when it registered this, in case its live
    /// record is gone by the time the user looks.
    pub app: String,
    pub cwd: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<Closer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Item {
    pub fn is_open(&self) -> bool {
        self.closed_at.is_none()
    }

    pub fn session(&self) -> Sender {
        Sender {
            harness: self.harness,
            session_id: self.session_id.clone(),
        }
    }
}

/// What an agent supplies; checked by [`NewItem::checked`].
#[derive(Debug, Clone, PartialEq)]
pub struct NewItem {
    pub kind: Kind,
    pub title: String,
    pub detail: Option<String>,
    pub options: Vec<String>,
}

impl NewItem {
    /// Trim, bound and validate. Text is shown in the user's terminal, so
    /// it is kept short and single-line where it is a heading.
    pub fn checked(self) -> Result<NewItem> {
        let title = self.title.trim().to_string();
        if title.is_empty() {
            bail!("a title is required");
        }
        if title.contains('\n') {
            bail!("the title must be one line; put the rest in the detail");
        }
        if title.chars().count() > TITLE_MAX {
            bail!(
                "the title is over {TITLE_MAX} characters; shorten it and put the rest in the detail"
            );
        }
        let detail = self
            .detail
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        if detail
            .as_ref()
            .is_some_and(|d| d.chars().count() > DETAIL_MAX)
        {
            bail!("the detail is over {DETAIL_MAX} characters");
        }
        let options: Vec<String> = self
            .options
            .into_iter()
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .collect();
        if self.kind == Kind::Action && !options.is_empty() {
            bail!("options belong to a decision; an action has none");
        }
        if options.len() > OPTIONS_MAX {
            bail!("at most {OPTIONS_MAX} options");
        }
        if options
            .iter()
            .any(|o| o.contains('\n') || o.chars().count() > OPTION_MAX)
        {
            bail!("each option is one line of at most {OPTION_MAX} characters");
        }
        Ok(NewItem {
            kind: self.kind,
            title,
            detail,
            options,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Doc {
    version: u32,
    items: Vec<Item>,
}

impl Default for Doc {
    fn default() -> Self {
        Self {
            version: 1,
            items: Vec::new(),
        }
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self {
            dir: crate::state::root(home),
        }
    }

    fn prepare(&self) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        if fs::symlink_metadata(&self.dir)?.file_type().is_symlink() {
            bail!("state directory must not be a symlink");
        }
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        self.prepare()?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join("needs.lock"))?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.lock()?;
        Ok(f)
    }

    fn read(&self) -> Result<Doc> {
        let mut f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join("needs.json"))
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Doc::default()),
            Err(e) => return Err(e.into()),
        };
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        let file: Doc = serde_json::from_str(&s)
            .context("reading needs.json; refusing to overwrite invalid data")?;
        if file.version != 1 {
            bail!("unsupported needs.json version {}", file.version);
        }
        Ok(file)
    }

    fn write(&self, file: &Doc) -> Result<()> {
        let tmp = self
            .dir
            .join(format!("needs.{}.tmp", crate::send::new_id()));
        let result = (|| -> Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(file)?)?;
            f.sync_all()?;
            fs::rename(&tmp, self.dir.join("needs.json"))?;
            File::open(&self.dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    /// Every item, oldest first, closed ones included.
    pub fn list(&self) -> Result<Vec<Item>> {
        let _lock = self.lock()?;
        Ok(self.read()?.items)
    }

    /// Register an item for a session. The same open item (same session,
    /// kind and title) is returned, not duplicated, so an agent that asks
    /// again after a restart doesn't pile up copies. The flag says whether
    /// it was new.
    pub fn add(
        &self,
        new: NewItem,
        me: &Sender,
        app: &str,
        cwd: &str,
        now: DateTime<Utc>,
    ) -> Result<(Item, bool)> {
        let new = new.checked()?;
        let _lock = self.lock()?;
        let mut file = self.read()?;
        if let Some(same) = file.items.iter().find(|i| {
            i.is_open()
                && i.harness == me.harness
                && i.session_id == me.session_id
                && i.kind == new.kind
                && i.title == new.title
        }) {
            return Ok((same.clone(), false));
        }
        let id = loop {
            let raw = crate::send::new_id();
            let id = format!("n-{}", &raw[raw.len() - 8..]);
            if file.items.iter().all(|i| i.id != id) {
                break id;
            }
        };
        let item = Item {
            id,
            kind: new.kind,
            title: new.title,
            detail: new.detail,
            options: new.options,
            harness: me.harness,
            session_id: me.session_id.clone(),
            app: app.into(),
            cwd: cwd.into(),
            created_at: now,
            closed_at: None,
            closed_by: None,
            note: None,
        };
        file.items.push(item.clone());
        prune(&mut file, now);
        self.write(&file)?;
        Ok((item, true))
    }

    /// The item an ID or unique ID prefix names.
    pub fn find(&self, id: &str) -> Result<Item> {
        let items = self.list()?;
        find_in(&items, id).cloned()
    }

    /// Close an item. `by` is the calling session, or `None` for the user
    /// outside any session; a session may close only its own items. Closing
    /// a closed item changes nothing; the flag says whether it was open.
    pub fn close(
        &self,
        id: &str,
        by: Option<&Sender>,
        note: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(Item, bool)> {
        let _lock = self.lock()?;
        let mut file = self.read()?;
        let key = find_in(&file.items, id)?.id.clone();
        let item = file
            .items
            .iter_mut()
            .find(|i| i.id == key)
            .expect("found above");
        if let Some(me) = by
            && (item.harness != me.harness || item.session_id != me.session_id)
        {
            bail!(
                "{} belongs to another session; only that session or the user can close it",
                item.id
            );
        }
        if !item.is_open() {
            return Ok((item.clone(), false));
        }
        item.closed_at = Some(now);
        item.closed_by = Some(if by.is_some() {
            Closer::Agent
        } else {
            Closer::User
        });
        item.note = note
            .map(|n| n.trim().chars().take(DETAIL_MAX).collect::<String>())
            .filter(|n| !n.is_empty());
        let closed = item.clone();
        prune(&mut file, now);
        self.write(&file)?;
        Ok((closed, true))
    }
}

fn prune(file: &mut Doc, now: DateTime<Utc>) {
    let cutoff = now - Duration::days(KEEP_CLOSED_DAYS);
    file.items
        .retain(|i| i.closed_at.is_none_or(|closed| closed > cutoff));
}

fn find_in<'a>(items: &'a [Item], id: &str) -> Result<&'a Item> {
    let id = id.trim();
    if id.is_empty() {
        bail!("an item ID is required; see `provenance needs`");
    }
    if let Some(exact) = items.iter().find(|i| i.id == id) {
        return Ok(exact);
    }
    let mut matches = items.iter().filter(|i| i.id.starts_with(id));
    match (matches.next(), matches.next()) {
        (Some(one), None) => Ok(one),
        (Some(_), Some(_)) => bail!("{id} matches more than one item; use more of the ID"),
        _ => bail!("no item {id}; see `provenance needs`"),
    }
}

/// One item with what the live record says about its session.
pub struct Row {
    pub item: Item,
    /// From the session's live record; `None` when it has none.
    pub state: Option<State>,
    /// The app and folder now, falling back to those at registration.
    pub app: String,
    pub cwd: String,
}

/// How the session reads in the list: harness and app, then folder.
fn place(row: &Row) -> String {
    let who = if row.app.is_empty() {
        render::harness_name(row.item.harness).to_string()
    } else {
        format!("{} · {}", render::harness_name(row.item.harness), row.app)
    };
    match Path::new(&row.cwd).file_name().and_then(|n| n.to_str()) {
        Some(folder) => format!("{who} · {folder}"),
        None => who,
    }
}

/// The list the user reads. Oldest first: the longest wait is on top.
pub fn render_list(rows: &[Row], style: &Style, now: DateTime<Utc>) -> String {
    let open: Vec<&Row> = rows.iter().filter(|r| r.item.is_open()).collect();
    let closed: Vec<&Row> = rows.iter().filter(|r| !r.item.is_open()).collect();
    let mut out = String::new();
    if open.is_empty() {
        out.push_str("Nothing needs you.\n");
    } else {
        let count = |k: Kind| open.iter().filter(|r| r.item.kind == k).count();
        out.push_str(&style.paint(
            "1;33",
            &format!(
                "NEEDS YOU · {} ({} decision{}, {} action{})",
                open.len(),
                count(Kind::Decision),
                plural(count(Kind::Decision)),
                count(Kind::Action),
                plural(count(Kind::Action)),
            ),
        ));
        out.push('\n');
        for row in open {
            out.push('\n');
            out.push_str(&render_item(row, style, now));
        }
    }
    if !closed.is_empty() {
        out.push_str(&style.paint("2", "\nCLOSED\n"));
        for row in closed {
            let item = &row.item;
            let by = match item.closed_by {
                Some(Closer::Agent) => "by the agent",
                _ => "by you",
            };
            let when = item
                .closed_at
                .map(|t| render::ago(t, now))
                .unwrap_or_default();
            out.push_str(&style.paint(
                "2",
                &format!(
                    "{}  {}  {} · {when} ago {by}\n",
                    item.id,
                    clean(&item.title),
                    item.kind.word()
                ),
            ));
        }
    }
    out
}

fn render_item(row: &Row, style: &Style, now: DateTime<Utc>) -> String {
    let item = &row.item;
    let mut out = format!(
        "{}  {} · {} ago · {}\n",
        style.paint("1", &item.id),
        style.paint("1;33", &item.kind.word().to_ascii_uppercase(),),
        render::ago(item.created_at, now),
        clean(&place(row)),
    );
    out.push_str(&format!("  {}\n", style.paint("1", &clean(&item.title))));
    if let Some(detail) = &item.detail {
        for line in clean(detail).lines() {
            out.push_str(&format!("  {line}\n"));
        }
    }
    for (i, option) in item.options.iter().enumerate() {
        let letter = char::from(b'a' + u8::try_from(i).unwrap_or(0));
        out.push_str(&format!("    ({letter}) {}\n", clean(option)));
    }
    if row.state == Some(State::Ended) {
        out.push_str(&style.paint("2", "  its session has ended; `go` resumes it\n"));
    }
    out.push_str(&style.paint(
        "2",
        &format!(
            "  provenance needs go {id} · provenance needs done {id}\n",
            id = item.id
        ),
    ));
    out
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Agent-written text, made safe to print in a terminal.
fn clean(text: &str) -> String {
    crate::terminal_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn home() -> PathBuf {
        let p = std::env::temp_dir().join(format!("prov-needs-{}", crate::send::new_id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn sender(id: &str) -> Sender {
        Sender {
            harness: Harness::ClaudeCode,
            session_id: id.into(),
        }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 5, 12, 0, 0).unwrap()
    }

    fn decision(title: &str) -> NewItem {
        NewItem {
            kind: Kind::Decision,
            title: title.into(),
            detail: None,
            options: vec!["rename".into(), "alias".into()],
        }
    }

    fn plain() -> Style {
        Style {
            color: false,
            links: false,
            width: None,
            verbose: false,
        }
    }

    #[test]
    fn registers_once_per_open_item_and_stores_privately() {
        let h = home();
        let store = Store::new(&h);
        let (a, new) = store
            .add(
                decision("Pick one"),
                &sender("s1"),
                "T3 Code",
                "/w/shop",
                now(),
            )
            .unwrap();
        assert!(new);
        assert!(a.id.starts_with("n-") && a.id.len() == 10);
        let (again, new) = store
            .add(
                decision("Pick one"),
                &sender("s1"),
                "T3 Code",
                "/w/shop",
                now(),
            )
            .unwrap();
        assert!(!new);
        assert_eq!(again.id, a.id);
        // Another session, or another title, is a different item.
        let (b, new) = store
            .add(decision("Pick one"), &sender("s2"), "", "/w/api", now())
            .unwrap();
        assert!(new && b.id != a.id);
        assert_eq!(store.list().unwrap().len(), 2);
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.dir.join("needs.json")), 0o600);
        assert_eq!(mode(store.dir.clone()), 0o700);
        fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn a_session_closes_only_its_own_items_and_the_user_closes_any() {
        let h = home();
        let store = Store::new(&h);
        let (item, _) = store
            .add(decision("Pick one"), &sender("s1"), "", "/w", now())
            .unwrap();
        let err = store
            .close(&item.id, Some(&sender("s2")), None, now())
            .unwrap_err();
        assert!(err.to_string().contains("another session"));
        let (closed, was_open) = store
            .close(
                &item.id,
                Some(&sender("s1")),
                Some("went with rename"),
                now(),
            )
            .unwrap();
        assert!(was_open);
        assert_eq!(closed.closed_by, Some(Closer::Agent));
        assert_eq!(closed.note.as_deref(), Some("went with rename"));
        // Closing again changes nothing, whoever asks.
        let (again, was_open) = store.close(&item.id, None, None, now()).unwrap();
        assert!(!was_open);
        assert_eq!(again.closed_by, Some(Closer::Agent));
        let (other, _) = store
            .add(decision("Another"), &sender("s1"), "", "/w", now())
            .unwrap();
        let (by_user, _) = store.close(&other.id, None, None, now()).unwrap();
        assert_eq!(by_user.closed_by, Some(Closer::User));
        fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn ids_match_by_unique_prefix() {
        let h = home();
        let store = Store::new(&h);
        let (item, _) = store
            .add(decision("Pick one"), &sender("s1"), "", "/w", now())
            .unwrap();
        assert_eq!(store.find(&item.id[..4]).unwrap().id, item.id);
        assert!(store.find("n-zzzz").is_err());
        assert!(store.find("").is_err());
        assert!(store.find("n-").is_ok(), "one item, so `n-` is unique");
        store
            .add(decision("Another"), &sender("s1"), "", "/w", now())
            .unwrap();
        assert!(
            store
                .find("n-")
                .unwrap_err()
                .to_string()
                .contains("more than one")
        );
        fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn closed_items_are_dropped_after_two_weeks() {
        let h = home();
        let store = Store::new(&h);
        let (old, _) = store
            .add(decision("Old"), &sender("s1"), "", "/w", now())
            .unwrap();
        store.close(&old.id, None, None, now()).unwrap();
        let later = now() + Duration::days(KEEP_CLOSED_DAYS + 1);
        store
            .add(decision("New"), &sender("s1"), "", "/w", later)
            .unwrap();
        let titles: Vec<_> = store.list().unwrap().into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["New"]);
        fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn input_is_bounded_and_kinds_keep_their_shape() {
        let bad = |n: NewItem| n.checked().unwrap_err().to_string();
        assert!(bad(decision("  ")).contains("title is required"));
        assert!(bad(decision("a\nb")).contains("one line"));
        assert!(bad(decision(&"a".repeat(TITLE_MAX + 1))).contains("over"));
        let mut n = decision("t");
        n.options = (0..=OPTIONS_MAX).map(|i| format!("o{i}")).collect();
        assert!(bad(n).contains("at most"));
        let mut n = decision("t");
        n.options = vec!["a\nb".into()];
        assert!(bad(n).contains("one line"));
        let action = NewItem {
            kind: Kind::Action,
            title: "grant access".into(),
            detail: Some("  ".into()),
            options: vec!["x".into()],
        };
        assert!(bad(action.clone()).contains("options belong to a decision"));
        let ok = NewItem {
            options: vec![],
            ..action
        }
        .checked()
        .unwrap();
        assert_eq!(ok.detail, None);
    }

    #[test]
    fn invalid_or_future_files_are_never_overwritten() {
        let h = home();
        let store = Store::new(&h);
        store
            .add(decision("Pick one"), &sender("s1"), "", "/w", now())
            .unwrap();
        fs::write(store.dir.join("needs.json"), r#"{"version":2,"items":[]}"#).unwrap();
        assert!(store.list().is_err());
        assert!(
            store
                .add(decision("x"), &sender("s1"), "", "/w", now())
                .is_err()
        );
        fs::write(store.dir.join("needs.json"), "not json").unwrap();
        assert!(store.list().is_err());
        fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn concurrent_adds_all_land() {
        let h = home();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let h = h.clone();
                std::thread::spawn(move || {
                    Store::new(&h)
                        .add(decision(&format!("q{i}")), &sender("s1"), "", "/w", now())
                        .is_ok()
                })
            })
            .collect();
        assert!(handles.into_iter().all(|h| h.join().unwrap()));
        assert_eq!(Store::new(&h).list().unwrap().len(), 8);
        fs::remove_dir_all(h).unwrap();
    }

    fn row(item: Item, state: Option<State>) -> Row {
        Row {
            app: item.app.clone(),
            cwd: item.cwd.clone(),
            item,
            state,
        }
    }

    fn item(kind: Kind, title: &str, minutes_ago: i64) -> Item {
        Item {
            id: format!("n-{minutes_ago:08x}"),
            kind,
            title: title.into(),
            detail: None,
            options: vec![],
            harness: Harness::Codex,
            session_id: "s".into(),
            app: "Codex Desktop".into(),
            cwd: "/w/shop".into(),
            created_at: now() - Duration::minutes(minutes_ago),
            closed_at: None,
            closed_by: None,
            note: None,
        }
    }

    #[test]
    fn list_shows_what_the_user_needs_to_act_and_where() {
        assert_eq!(render_list(&[], &plain(), now()), "Nothing needs you.\n");
        let mut d = item(Kind::Decision, "Pick a migration", 12);
        d.detail = Some("Two ways\nto do it".into());
        d.options = vec!["rename outright".into(), "add an alias".into()];
        let a = item(Kind::Action, "Grant the deploy token", 90);
        let text = render_list(&[row(d, None), row(a, Some(State::Ended))], &plain(), now());
        assert!(text.starts_with("NEEDS YOU · 2 (1 decision, 1 action)\n"));
        assert!(text.contains("DECISION · 12m ago · Codex · Codex Desktop · shop\n"));
        assert!(text.contains("  Pick a migration\n  Two ways\n  to do it\n"));
        assert!(text.contains("    (a) rename outright\n    (b) add an alias\n"));
        assert!(text.contains("ACTION · 1h ago"));
        assert!(text.contains("its session has ended; `go` resumes it"));
        assert!(text.contains("provenance needs go n-0000000c · provenance needs done n-0000000c"));
    }

    #[test]
    fn agent_text_cannot_inject_terminal_control_codes() {
        let mut d = item(Kind::Decision, "x\u{1b}[2Jy", 1);
        d.detail = Some("\u{1b}]8;;http://evil\u{7}".into());
        let text = render_list(&[row(d, None)], &plain(), now());
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains('\u{7}'));
    }

    #[test]
    fn closed_items_list_after_open_ones() {
        let mut done = item(Kind::Decision, "Old question", 300);
        done.closed_at = Some(now() - Duration::minutes(60));
        done.closed_by = Some(Closer::Agent);
        let text = render_list(&[row(done, None)], &plain(), now());
        assert!(text.starts_with("Nothing needs you.\n"));
        assert!(text.contains("CLOSED\n"));
        assert!(text.contains("Old question  decision · 1h ago by the agent"));
    }
}
