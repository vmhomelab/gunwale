//! Extensions: what the person asks for, what the engine has, and what the panels show.
//!
//! `crate::extensions` holds the rules and does the work on files; here they meet the web views.
//! Everything the engine is asked answers through the event loop, one step after the other.
//!
//! The normal windows have one list, one engine and one folder ([`Shared`]). A question, a popup and a
//! panel belong to the window where they are.

use std::cell::{Ref, RefCell, RefMut};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::overlay::PanelKind;
use super::windows::News;
use super::{Browser, UserEvent};
use crate::extensions::install::{self, InstallError, Prepared, Source};
use crate::extensions::{
    self, EngineStep, Extension, ExtensionStore, Origin, PopupTarget, StoreItem, TabPlace, UPDATE_INTERVAL_SECS,
    manifest,
};
use crate::i18n;
use crate::ipc::{Capability, Panel};
use crate::platform::{self, ExtensionMenuItem};
use crate::private_mode;
use crate::protocol::InternalPage;
use crate::storage::{Job, unix_now};
use crate::tabs::{Placement, TabId};
use crate::updater;
use crate::webview::PopupSignal;

/// The engine is asked again after its steps, in case one of them left something to do.
const MAX_ROUNDS: u8 = 3;
/// An answer of the engine that takes longer than this never comes: the view through which it was asked
/// can close meanwhile. Its list is there at once, and reading a large extension takes some seconds.
const LIST_LIMIT: Duration = Duration::from_secs(10);
const STEP_LIMIT: Duration = Duration::from_secs(45);
/// How often it is asked again then.
const ENGINE_TRIES: u8 = 2;
/// A question takes no yes before it was on screen for this long: the click may have been meant for
/// what was there before.
const QUESTION_GUARD: Duration = Duration::from_millis(500);
/// A question of the engine takes the keyboard from the popup a moment before it is on screen. Only
/// after this is it clear whether the person went somewhere else.
const POPUP_LEFT_WAIT: Duration = Duration::from_millis(150);
/// A click on the button of an extension takes the keyboard from its popup, which closes: within this
/// time the click means only that.
const REOPEN_GUARD: Duration = Duration::from_millis(300);
/// How long the keyboard may take to come back after the answer.
const POPUP_STAYS: Duration = Duration::from_millis(700);
/// Wait for the next look when a store did not answer.
const RETRY_CHECK: Duration = Duration::from_secs(3600);

/// Something about extensions that comes back through the event loop.
#[derive(Debug, Clone)]
pub enum ExtensionEvent {
    /// The files are ready, or not. The number tells which question this answers.
    Prepared(u64, Box<Result<Prepared, InstallError>>),
    /// The extensions that the engine has (id, on). The number is that of the question.
    Listed(u64, Option<Vec<(String, bool)>>),
    Stepped(u64, EngineStep, bool),
    /// A newer version is ready.
    Found(Box<Prepared>),
    /// The look for newer versions is over; whether every store answered.
    Checked(bool),
    /// From the popup with this number.
    Popup(u64, PopupSignal),
}

impl ExtensionEvent {
    /// Nobody is there to hear it: its files go.
    pub fn discard(self) {
        match self {
            Self::Prepared(_, prepared) => {
                if let Ok(prepared) = *prepared {
                    prepared.discard();
                }
            }
            Self::Found(prepared) => prepared.discard(),
            Self::Listed(..) | Self::Stepped(..) | Self::Checked(_) | Self::Popup(..) => {}
        }
    }
}

/// What the panel that adds an extension shows.
#[derive(Debug)]
enum Review {
    Loading,
    /// The person has to agree. True: to a new version of one that is there.
    Asking(Box<Prepared>, bool),
    /// The engine reads it, from this folder.
    Adding(String, PathBuf),
    Added(String),
    /// The person has to agree that it goes.
    Removing(String),
    Failed(&'static str),
}

/// The row of an extension in our menu for a page. The menu has one level of submenus: what is deeper
/// comes up with the names of the entries above it.
pub(super) fn menu_row(item: &ExtensionMenuItem) -> serde_json::Value {
    fn row(item: &ExtensionMenuItem, path: &str) -> serde_json::Value {
        let mut row = json!({
            "label": format!("{path}{}", item.label),
            "action": "extensionItem",
            "value": item.command.to_string(),
            "disabled": !item.enabled,
        });
        if let Some(checked) = item.checked {
            row["checked"] = json!(checked);
            row["icon"] = json!(if checked { "check" } else { "" });
        }
        row
    }
    fn flat(items: &[ExtensionMenuItem], path: &str, out: &mut Vec<serde_json::Value>) {
        for item in items {
            if item.children.is_empty() {
                out.push(row(item, path));
            } else {
                flat(&item.children, &format!("{path}{} › ", item.label), out);
            }
        }
    }
    let mut top = row(item, "");
    top["icon"] = json!("puzzle");
    if !item.children.is_empty() {
        let mut rows = Vec::new();
        flat(&item.children, "", &mut rows);
        top["submenu"] = json!(rows);
        top["action"] = serde_json::Value::Null;
    }
    top
}

/// What every normal window has in common.
#[derive(Default)]
struct Shared {
    store: ExtensionStore,
    /// The engine is busy with its list, and answers the window with this number.
    syncing: Option<u32>,
    /// Something changed meanwhile, or that window closed.
    sync_again: bool,
    /// The engine was asked at least once since the start.
    synced: bool,
    rounds: u8,
    steps: VecDeque<EngineStep>,
    /// Counts what the engine is asked: an answer that comes after all is not about the last question.
    asked: u64,
    /// When the last one is given up.
    answer_by: Option<Instant>,
    /// How often that happened since the engine was last up to date.
    given_up: u8,
    /// Whether each extension of the list runs, as the engine said it last.
    runs: HashMap<String, bool>,
    /// What the engine has of an extension until it takes the new version. It comes back if the engine
    /// refuses that one.
    before: HashMap<String, Extension>,
    /// Versions that the engine refused. They are not fetched again.
    failed: HashMap<String, String>,
    /// Folders of removed extensions, to delete once the engine let them go.
    gone: Vec<(String, PathBuf)>,
    /// Folders that an earlier run left behind. The engine may use one of them until it matches the list.
    leftovers: Vec<PathBuf>,
    /// New versions that may do more than the ones before: the person has to agree.
    waiting: HashMap<String, Prepared>,
    /// The engine refused these.
    refused: HashSet<String>,
    /// The window with this number looks for newer versions.
    checking: Option<u32>,
    next_check: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Extensions {
    shared: Rc<RefCell<Shared>>,
    review: Option<Review>,
    /// When the panel started to show it.
    review_since: Option<Instant>,
    /// The question that [`ExtensionEvent::Prepared`] has to answer. Older answers are thrown away.
    question: u64,
    /// The tab of a store where the person removed an extension. Its button changes with the page.
    store_tab: Option<TabId>,
    /// Where the button is: popups open under it.
    corner: (f64, f64),
    /// Counts the popups: what an older one still says is not about the one that is open.
    popup: u64,
    /// A factory reset waits until the engine forgot the extensions.
    reset_waits: bool,
    /// The extension whose popup closed because the person clicked somewhere else, and when.
    popup_closed: Option<(String, Instant)>,
    /// The top bar has buttons of extensions.
    shows_pinned: bool,
    /// The popup lost the keyboard: when to see why.
    popup_left: Option<Instant>,
    /// Because the engine asks something for it.
    popup_asking: bool,
    /// The keyboard is on its way back from such a question until then.
    popup_stays: Option<Instant>,
}

impl Extensions {
    pub fn load(path: &std::path::Path) -> Self {
        let shared = Shared { store: ExtensionStore::load_lazy(path), ..Shared::default() };
        Self { shared: Rc::new(RefCell::new(shared)), ..Self::default() }
    }

    /// For another window of the same profile.
    pub fn beside(other: &Self) -> Self {
        Self { shared: Rc::clone(&other.shared), ..Self::default() }
    }

    pub fn wants_engine(&self) -> bool {
        self.shared.borrow().store.wants_engine()
    }
}

impl Shared {
    /// The person's choice has not reached the engine, although nothing is on its way any more.
    fn is_stuck(&self, e: &Extension) -> bool {
        self.syncing.is_none() && self.runs.get(&e.id).is_some_and(|runs| *runs != e.enabled)
    }

    /// The engine has the new version of `id`, or nothing of it any more. Returns the folders that it has
    /// left.
    fn let_go(&mut self, id: &str) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        self.gone.retain(|(gone, dir)| {
            let stays = gone != id;
            if !stays {
                folders.push(dir.clone());
            }
            stays
        });
        folders.extend(self.before.remove(id).and_then(|old| old.own_folder().map(PathBuf::from)));
        // The folder of a file that was added twice.
        folders.retain(|dir| self.store.get(id).is_none_or(|e| e.dir != *dir));
        folders
    }

    /// The engine doesn't take the new version of `id`: the one from before stays, if there was one.
    /// Returns the folder that nobody needs.
    fn take_back(&mut self, id: &str) -> Option<PathBuf> {
        let mut old = self.before.remove(id)?;
        let e = self.store.get_mut(id)?;
        (old.enabled, old.pinned, old.in_engine) = (e.enabled, e.pinned, true);
        if self.gone.iter().any(|(gone, _)| gone == id) {
            // There was one between the two, and the engine may have taken it.
            old.loaded = None;
        }
        let refused = std::mem::replace(e, old);
        self.failed.insert(refused.id.clone(), refused.version.clone());
        refused.own_folder().map(PathBuf::from)
    }

    /// When to look for newer versions: once a day, and never right at the start.
    fn plan_check(&mut self, now: Instant) {
        let wanted = self.store.auto_update && self.store.extensions.iter().any(|e| e.enabled && e.origin.is_store());
        self.next_check = wanted.then(|| {
            let due = self.store.last_check.saturating_add(UPDATE_INTERVAL_SECS).saturating_sub(unix_now());
            let wait = due.clamp(0, UPDATE_INTERVAL_SECS) as u64;
            now + Duration::from_secs(wait.max(updater::STARTUP_DELAY_SECS + 10))
        });
    }
}

impl Browser {
    /// Whether this window can have extensions.
    pub(super) fn has_extensions(&self) -> bool {
        platform::EXTENSIONS && !self.is_private()
    }

    /// Whether it shows them too. The window of an installed site has no toolbar, but they work in its page.
    pub(super) fn shows_extensions(&self) -> bool {
        self.has_extensions() && self.is_normal()
    }

    fn shared(&self) -> Ref<'_, Shared> {
        self.extensions.shared.borrow()
    }

    /// Never keep it over a call of another method: that may want it too.
    fn shared_mut(&self) -> RefMut<'_, Shared> {
        self.extensions.shared.borrow_mut()
    }

    /// There are extensions, but the engine was started without them.
    fn extensions_need_restart(&self) -> bool {
        self.shared().store.has_enabled() && !self.engine_switches.extensions
    }

    /// Called once for each window, when its first tabs are open.
    pub(super) fn start_extensions(&mut self) {
        // The other windows find everything done, and one of them may hold files that wait for an answer.
        if !self.has_extensions() || !self.leads() {
            return;
        }
        let (root, file) = (self.extensions_dir(), self.paths.extensions_file());
        // No list beside a file of it: it could not be read, and nobody knows which folders are used.
        let is_lost = self.shared().store == ExtensionStore::default()
            && (file.exists() || crate::config::set_aside(&file).exists());
        if root.exists() && !is_lost {
            let used: Vec<PathBuf> = self.shared().store.extensions.iter().map(|e| e.dir.clone()).collect();
            self.shared_mut().leftovers = extensions::leftovers(&root, &used);
        }
        if !self.engine_switches.extensions || !self.shared().store.is_out_of_date() {
            self.remove_leftovers();
        }
        if self.engine_switches.extensions {
            let (renewed, out_of_date) = {
                let mut shared = self.shared_mut();
                shared.plan_check(Instant::now());
                (shared.store.renew_compat(), shared.store.is_out_of_date())
            };
            if renewed {
                self.save_extensions();
            }
            if out_of_date {
                self.sync_extensions();
            }
        }
    }

    /// This window closes, and others may stay: what it was in the middle of goes on in one of them.
    pub(super) fn leave_extensions(&mut self) {
        self.drop_review();
        let was_syncing = {
            let mut shared = self.shared_mut();
            if shared.checking == Some(self.number) {
                shared.checking = None;
                shared.next_check = Some(Instant::now() + RETRY_CHECK);
            }
            let was_syncing = shared.syncing == Some(self.number);
            if was_syncing {
                (shared.syncing, shared.answer_by) = (None, None);
                shared.sync_again = true;
            }
            was_syncing
        };
        if was_syncing {
            self.tell_windows(News::Extensions);
        }
    }

    /// Another window changed something.
    pub(super) fn follow_extensions(&mut self) {
        self.close_lost_extension_pages();
        self.show_extensions_again();
        let was_left = {
            let mut shared = self.shared_mut();
            shared.syncing.is_none() && std::mem::take(&mut shared.sync_again)
        };
        if was_left {
            self.sync_extensions();
        }
        self.tell_reset();
    }

    fn extensions_dir(&self) -> PathBuf {
        self.paths.data_dir.join(extensions::EXTENSIONS_DIR)
    }

    fn save_extensions(&self) {
        if !self.has_extensions() {
            return;
        }
        let shared = self.shared();
        if shared.store == ExtensionStore::default() {
            // As it was before the first one.
            self.storage.send(Job::RemoveFile { path: self.paths.extensions_file() });
        } else {
            self.save_file(self.paths.extensions_file(), &shared.store);
        }
    }

    fn extension_events(&self) -> impl Fn(ExtensionEvent) + Clone + Send + use<> {
        let (proxy, window) = (self.proxy.clone(), self.views.window_id());
        move |event| {
            let _ = proxy.send_event(UserEvent::Extension { window, event });
        }
    }

    pub(super) fn on_extension_event(&mut self, event: ExtensionEvent) {
        match event {
            ExtensionEvent::Prepared(question, result) => self.on_extension_prepared(question, *result),
            ExtensionEvent::Listed(asked, known) if self.is_last_question(asked) => self.on_extensions_listed(known),
            ExtensionEvent::Stepped(asked, step, ok) if self.is_last_question(asked) => {
                self.on_extension_step(step, ok);
            }
            // The engine did it after all, only too late: the next look at its list tells.
            ExtensionEvent::Listed(..) | ExtensionEvent::Stepped(..) => {}
            ExtensionEvent::Found(prepared) => self.on_extension_update(*prepared),
            ExtensionEvent::Checked(answered) => self.on_extensions_checked(answered),
            ExtensionEvent::Popup(popup, signal) if popup == self.extensions.popup => self.on_extension_popup(signal),
            ExtensionEvent::Popup(..) => {}
        }
    }

    // ------------------------------------------------------------------
    // Adding
    // ------------------------------------------------------------------

    /// Add what `link` points to, or without one what the open page of a store is about.
    pub(super) fn add_extension(&mut self, link: Option<&str>) {
        let item = match link {
            Some(link) => extensions::parse_link(link),
            None => self.tabs.active().and_then(|t| extensions::store_item(&t.url)),
        };
        match item {
            Some(item) => self.add_store_extension(item),
            None => self.set_review(Review::Failed("link")),
        }
    }

    fn add_store_extension(&mut self, item: StoreItem) {
        if self.is_private() {
            self.set_review(Review::Failed("private"));
        } else if self.extensions_need_restart() && self.shared().store.get(&item.id).is_some_and(|e| e.enabled) {
            // It is there already, and only waits for the restart.
            self.set_review(Review::Added(item.id));
        } else {
            self.prepare_extension(Source::Store(item));
        }
    }

    /// The button on a page of the Chrome Web Store. `page` is its address, as the engine knows it.
    pub(super) fn on_store_button(&mut self, page: &str, remove: bool) {
        let Some(item) = extensions::store_item(page).filter(|_| platform::EXTENSIONS) else { return };
        // The page can send this as often as it likes. One question is enough.
        if matches!(
            self.extensions.review,
            Some(Review::Loading | Review::Asking(..) | Review::Adding(..) | Review::Removing(_))
        ) {
            return;
        }
        let known = self.shared().store.get(&item.id).is_some();
        if remove && known {
            self.set_review(Review::Removing(item.id));
        } else if !remove {
            self.add_store_extension(item);
        }
    }

    /// The engine wants to fetch an extension by itself, for a button that our script does not know.
    pub(super) fn on_engine_extension(&mut self, tab: TabId, wanted: &str) {
        let page = self.tabs.get(tab).and_then(|t| extensions::store_item(&t.url));
        if let Some(item) = page.filter(|item| item.id == wanted) {
            self.add_store_extension(item);
        }
    }

    pub(super) fn add_extension_file(&mut self, folder: bool) {
        if !self.has_extensions() {
            return;
        }
        let source = if folder {
            self.views.pick_folder(None).map(Source::Folder)
        } else {
            let kind = i18n::t(&self.config.language, "extensions.fileKind");
            self.views.pick_extension_file(&kind).map(Source::File)
        };
        if let Some(source) = source {
            self.prepare_extension(source);
        }
    }

    fn prepare_extension(&mut self, source: Source) {
        self.set_review(Review::Loading);
        let (question, send) = (self.extensions.question, self.extension_events());
        let started = install::spawn(source, self.extensions_dir(), self.config.language.clone(), move |result| {
            send(ExtensionEvent::Prepared(question, Box::new(result)));
        });
        if let Err(e) = started {
            self.on_extension_prepared(question, Err(e));
        }
    }

    /// Show something else in the panel.
    fn set_review(&mut self, review: Review) {
        self.drop_review();
        self.extensions.review = Some(review);
        self.show_review();
    }

    /// Forget what the panel is about, also when it closes. Files that wait for an answer go away.
    pub(super) fn drop_review(&mut self) {
        self.extensions.question += 1;
        if let Some(Review::Asking(prepared, _)) = self.extensions.review.take() {
            prepared.discard();
        }
    }

    fn on_extension_prepared(&mut self, question: u64, result: Result<Prepared, InstallError>) {
        if question != self.extensions.question || !matches!(self.extensions.review, Some(Review::Loading)) {
            if let Ok(prepared) = result {
                prepared.discard();
            }
            return;
        }
        self.extensions.review = Some(match result {
            Ok(prepared) => {
                let (known, is_full) = {
                    let shared = self.shared();
                    (shared.store.get(&prepared.id).is_some(), shared.store.is_full())
                };
                if is_full && !known {
                    prepared.discard();
                    Review::Failed("full")
                } else {
                    Review::Asking(Box::new(prepared), known)
                }
            }
            Err(e) => Review::Failed(e.key()),
        });
        self.show_review();
    }

    /// Show the question about a new version that may do more.
    pub(super) fn review_extension_update(&mut self, id: &str) {
        let waiting = self.shared_mut().waiting.remove(id);
        let Some(prepared) = waiting else { return };
        self.set_review(Review::Asking(Box::new(prepared), true));
        self.extensions_changed();
    }

    /// The answer of the person to what the extension may do.
    pub(super) fn confirm_extension(&mut self, accept: bool) {
        if !accept {
            self.hide_overlay();
            self.focus_active();
            return;
        }
        if self.extensions.review_since.is_some_and(|at| at.elapsed() < QUESTION_GUARD) {
            return;
        }
        // Only a question that is on screen can be answered.
        match self.extensions.review.take() {
            Some(Review::Asking(prepared, _)) => {
                let (id, dir) = (prepared.id.clone(), prepared.dir.clone());
                self.put_extension(*prepared);
                if let Some(e) = self.shared_mut().store.get_mut(&id) {
                    e.enabled = true;
                }
                self.save_extensions();
                let runs = self.engine_switches.extensions;
                self.extensions.review = Some(if runs { Review::Adding(id, dir) } else { Review::Added(id) });
                self.show_review();
                self.sync_extensions();
            }
            Some(Review::Removing(id)) => {
                self.hide_overlay();
                self.extensions.store_tab = self.tabs.active_id();
                self.remove_extension(&id);
            }
            other => self.extensions.review = other,
        }
    }

    fn put_extension(&mut self, prepared: Prepared) {
        let unused = {
            let mut shared = self.shared_mut();
            let (id, dir) = (prepared.id.clone(), prepared.dir.clone());
            shared.refused.remove(&id);
            shared.failed.remove(&id);
            if let Some(older) = shared.waiting.remove(&id) {
                older.discard();
            }
            let old = shared.store.put(prepared);
            shared.plan_check(Instant::now());
            match old {
                // The engine has this one, and not a newer one that it never got to read.
                Some(old) if old.is_in_engine() && !shared.before.contains_key(&id) => {
                    shared.before.insert(id, old);
                    None
                }
                old => {
                    let old = old.and_then(|old| old.own_folder().map(PathBuf::from)).filter(|old| *old != dir);
                    if shared.syncing.is_some() {
                        // The engine may be reading it right now.
                        shared.gone.extend(old.map(|old| (id, old)));
                        None
                    } else {
                        old
                    }
                }
            }
        };
        self.remove_folders(unused);
        self.save_extensions();
        self.extensions_changed();
    }

    // ------------------------------------------------------------------
    // The engine
    // ------------------------------------------------------------------

    /// Make the engine match the list. It answers through [`ExtensionEvent`].
    fn sync_extensions(&mut self) {
        if !self.engine_switches.extensions {
            // Nothing holds the files, and the next start reads the list anyway.
            let unused: Vec<PathBuf> = {
                let shared = &mut *self.shared_mut();
                let before = shared.before.drain().filter_map(|(_, old)| old.own_folder().map(PathBuf::from));
                let unused = shared.gone.drain(..).map(|(_, dir)| dir).chain(before).collect::<Vec<_>>();
                unused.into_iter().filter(|dir| shared.store.extensions.iter().all(|e| e.dir != *dir)).collect()
            };
            self.remove_folders(unused);
            return;
        }
        {
            let mut shared = self.shared_mut();
            if shared.syncing.is_some() {
                shared.sync_again = true;
                return;
            }
            shared.rounds = 0;
        }
        self.ask_engine_for_extensions();
    }

    /// A website opens: see once whether the engine still has what it should.
    pub(super) fn check_extensions_once(&mut self) {
        if self.engine_switches.extensions && !self.shared().synced {
            self.sync_extensions();
        }
    }

    /// The number of the next question to the engine, which has to answer within `limit`.
    fn next_question(&self, limit: Duration) -> u64 {
        let mut shared = self.shared_mut();
        shared.syncing = Some(self.number);
        shared.answer_by = Some(Instant::now() + limit);
        shared.asked += 1;
        shared.asked
    }

    fn is_last_question(&self, asked: u64) -> bool {
        let shared = self.shared();
        shared.asked == asked && shared.syncing == Some(self.number)
    }

    fn ask_engine_for_extensions(&mut self) {
        let asked = self.next_question(LIST_LIMIT);
        {
            let mut shared = self.shared_mut();
            shared.synced = true;
            shared.rounds += 1;
        }
        let send = self.extension_events();
        match self.views.site_profile() {
            Ok(view) => platform::list_extensions(view, move |known| send(ExtensionEvent::Listed(asked, known))),
            Err(e) => {
                tracing::error!("the extensions can't be reached: {e}");
                self.finish_sync();
            }
        }
    }

    fn on_extensions_listed(&mut self, known: Option<Vec<(String, bool)>>) {
        let Some(known) = known else {
            self.finish_sync();
            return;
        };
        let (left, nothing_to_do) = {
            let shared = &mut *self.shared_mut();
            let has = |id: &str| known.iter().any(|(known, _)| known == id);
            shared.store.removed.retain(|id| has(id));
            let of_list = known.iter().filter(|(id, _)| shared.store.get(id).is_some());
            shared.runs = of_list.cloned().collect();
            let let_go: Vec<String> = shared.gone.iter().map(|(id, _)| id.clone()).filter(|id| !has(id)).collect();
            let left: Vec<PathBuf> = let_go.iter().flat_map(|id| shared.let_go(id)).collect();
            shared.steps = shared.store.plan(&known).into();
            (left, shared.steps.is_empty())
        };
        self.remove_folders(left);
        if nothing_to_do {
            self.finish_sync();
        } else {
            self.next_extension_step();
        }
    }

    fn next_extension_step(&mut self) {
        let next = self.shared_mut().steps.pop_front();
        let Some(step) = next else {
            let rounds = self.shared().rounds;
            if rounds < MAX_ROUNDS {
                // The engine keeps an extension off that was off before it got a new version.
                self.ask_engine_for_extensions();
            } else {
                self.finish_sync();
            }
            return;
        };
        if let EngineStep::Add { id, .. } = &step {
            // On the disk before the engine has it: an end right after that must not leave one behind
            // that the list doesn't know.
            let is_new =
                self.shared_mut().store.get_mut(id).is_some_and(|e| !std::mem::replace(&mut e.in_engine, true));
            if is_new {
                self.save_extensions();
            }
        }
        let (asked, send) = (self.next_question(STEP_LIMIT), self.extension_events());
        match self.views.site_profile() {
            Ok(view) => {
                platform::change_extension(view, step.clone(), move |ok| send(ExtensionEvent::Stepped(asked, step, ok)))
            }
            Err(e) => {
                tracing::error!("the extensions can't be reached: {e}");
                self.finish_sync();
            }
        }
    }

    fn on_extension_step(&mut self, step: EngineStep, ok: bool) {
        let left: Vec<PathBuf> = {
            let shared = &mut *self.shared_mut();
            match step {
                EngineStep::Add { id, dir } => {
                    // It may have been changed again while the engine was reading it.
                    let is_this = shared.store.get(&id).is_some_and(|e| e.dir == dir);
                    match shared.store.get_mut(&id).filter(|_| is_this) {
                        Some(e) if ok => {
                            e.loaded = Some(e.version.clone());
                            shared.let_go(&id)
                        }
                        Some(_) if shared.before.contains_key(&id) => {
                            tracing::warn!("the engine keeps the version before of {id}");
                            shared.take_back(&id).into_iter().collect()
                        }
                        Some(e) => {
                            e.enabled = false;
                            shared.refused.insert(id);
                            Vec::new()
                        }
                        None => Vec::new(),
                    }
                }
                EngineStep::Remove { id } if ok => {
                    shared.store.removed.retain(|r| *r != id);
                    shared.let_go(&id)
                }
                EngineStep::Enable { id, on } if ok => {
                    shared.runs.insert(id, on);
                    Vec::new()
                }
                // The list of the engine still says how it is: see `is_stuck`.
                EngineStep::Remove { .. } | EngineStep::Enable { .. } => Vec::new(),
            }
        };
        self.remove_folders(left);
        self.next_extension_step();
    }

    fn finish_sync(&mut self) {
        let again = {
            let mut shared = self.shared_mut();
            (shared.syncing, shared.answer_by) = (None, None);
            shared.steps.clear();
            std::mem::take(&mut shared.sync_again)
        };
        if again {
            self.sync_extensions();
            return;
        }
        let is_done = !self.shared().store.is_out_of_date();
        if is_done {
            self.shared_mut().given_up = 0;
            self.remove_leftovers();
        }
        self.save_extensions();
        if let Some(tab) = self.extensions.store_tab.take()
            && self.tabs.get(tab).is_some_and(|t| extensions::store_item(&t.url).is_some())
        {
            self.reload_view(tab);
        }
        if let Some(Review::Adding(id, dir)) = &self.extensions.review {
            let is_there = {
                let shared = self.shared();
                shared.store.get(id).is_some_and(|e| e.enabled && e.loaded.is_some() && e.dir == *dir)
            };
            self.extensions.review = Some(if is_there { Review::Added(id.clone()) } else { Review::Failed("refused") });
            self.show_review();
        }
        self.extensions_changed();
        self.tell_reset();
    }

    /// The engine never answered the last question. The next one goes through a view that is there now.
    fn give_up_answer(&mut self) {
        let again = {
            let mut shared = self.shared_mut();
            (shared.syncing, shared.answer_by) = (None, None);
            shared.given_up += 1;
            shared.given_up <= ENGINE_TRIES
        };
        tracing::warn!("the engine doesn't answer about the extensions");
        if again {
            self.sync_extensions();
        } else {
            self.finish_sync();
        }
    }

    /// Only what lies in our own folder: the list is a file that somebody can change.
    fn remove_folders(&self, folders: impl IntoIterator<Item = PathBuf>) {
        let root = self.extensions_dir();
        folders.into_iter().filter(|dir| dir.parent() == Some(&root)).for_each(install::remove_folder);
    }

    fn remove_leftovers(&mut self) {
        let left = std::mem::take(&mut self.shared_mut().leftovers);
        self.remove_folders(left);
    }

    /// The factory reset goes on when the engine forgot the extensions, or can't.
    fn tell_reset(&mut self) {
        let (is_over, ok) = {
            let shared = self.shared();
            (shared.syncing.is_none() && !shared.sync_again, shared.store.removed.is_empty())
        };
        if is_over && std::mem::take(&mut self.extensions.reset_waits) {
            self.clear_step_done(ok);
        }
    }

    // ------------------------------------------------------------------
    // What the person does with them
    // ------------------------------------------------------------------

    pub(super) fn set_extension_enabled(&mut self, id: &str, enabled: bool) {
        {
            let mut shared = self.shared_mut();
            let Some(e) = shared.store.get_mut(id) else { return };
            e.enabled = enabled;
            shared.refused.remove(id);
            shared.plan_check(Instant::now());
        }
        self.close_lost_extension_pages();
        self.save_extensions();
        self.sync_extensions();
        self.extensions_changed();
    }

    /// The pages of an extension go with it.
    fn close_lost_extension_pages(&mut self) {
        let is_on = |id: &str| self.shared().store.get(id).is_some_and(|e| e.enabled);
        let is_lost = |url: &str| extensions::id_in_url(url).is_some_and(|id| !is_on(id));
        let open: Vec<TabId> = self.tabs.tabs().iter().filter(|t| is_lost(&t.url)).map(|t| t.id).collect();
        for tab in open {
            if self.tabs.len() == 1 {
                // Closing the last tab may close the window, which nobody asked for.
                self.load_in_tab(Some(tab), &InternalPage::NewTab.display_url());
            } else {
                self.close_tab(tab);
            }
        }
    }

    pub(super) fn remove_extension(&mut self, id: &str) {
        self.take_out(&[id.to_string()]);
    }

    fn take_out(&mut self, ids: &[String]) {
        {
            let shared = &mut *self.shared_mut();
            for id in ids {
                let dir = shared.store.remove(id);
                shared.gone.extend(dir.map(|dir| (id.clone(), dir)));
                if let Some(waiting) = shared.waiting.remove(id) {
                    waiting.discard();
                }
                shared.refused.remove(id);
                shared.failed.remove(id);
                shared.runs.remove(id);
            }
            shared.plan_check(Instant::now());
        }
        self.close_lost_extension_pages();
        self.save_extensions();
        self.sync_extensions();
        self.extensions_changed();
    }

    /// The browser is reset to how it came. Returns whether that worked, or `None` while the engine still
    /// has to forget something: [`clear_step_done`](Self::clear_step_done) hears of the end.
    pub(super) fn remove_all_extensions(&mut self) -> Option<bool> {
        let ids: Vec<String> = self.shared().store.extensions.iter().map(|e| e.id.clone()).collect();
        {
            let store = &mut self.shared_mut().store;
            (store.auto_update, store.last_check) = (true, 0);
        }
        self.take_out(&ids);
        if !self.engine_switches.extensions {
            // The engine runs none, and forgets what it knows of them at the next start.
            return Some(true);
        }
        let (waits, ok) = {
            let shared = self.shared();
            (shared.syncing.is_some(), shared.store.removed.is_empty())
        };
        self.extensions.reset_waits = waits;
        (!waits).then_some(ok)
    }

    pub(super) fn open_extension_options(&mut self, id: &str) {
        let url = self.shared().store.get(id).and_then(|e| Some(e.page_url(e.options.as_deref()?)));
        let Some(url) = url else { return };
        self.hide_overlay();
        self.open_extension_page(&url);
    }

    /// Show a page of an extension in a tab, the same one if it is open already.
    fn open_extension_page(&mut self, url: &str) {
        let id = extensions::id_in_url(url);
        let is_on = id.is_some_and(|id| self.shared().store.get(id).is_some_and(|e| e.enabled));
        if !is_on || !self.engine_switches.extensions {
            return;
        }
        let open = self.tabs.tabs().iter().find(|t| t.url == url).map(|t| t.id);
        match open {
            Some(id) => self.activate_tab(id),
            None => {
                self.open_tab(url, Placement::AfterActive);
            }
        }
    }

    /// Something in the engine wants a tab with an address of an extension.
    pub(super) fn on_extension_page_wanted(&mut self, url: &str, source: &str, by_person: bool) {
        let wanted = self.shared().store.tab_to_open(url, source, by_person);
        let Some(tab) = wanted.filter(|_| self.engine_switches.extensions) else { return };
        match tab.place {
            TabPlace::Behind => self.open_behind(self.tabs.active_id(), &tab.url, Placement::AfterActive),
            TabPlace::Front => {
                self.open_tab(&tab.url, Placement::AfterActive);
            }
            TabPlace::OpenOne => self.open_extension_page(&tab.url),
        }
    }

    pub(super) fn open_extension_store(&mut self, edge: bool) {
        self.hide_overlay();
        self.open_tab(if edge { extensions::EDGE_STORE } else { extensions::CHROME_STORE }, Placement::AfterActive);
    }

    // ------------------------------------------------------------------
    // The toolbar
    // ------------------------------------------------------------------

    /// The buttons of the extensions that the person wants in sight. Their pictures are too large for
    /// the state of the top bar, which goes there with every change of a tab.
    pub(super) fn send_pinned_extensions(&mut self) {
        let pinned: Vec<serde_json::Value> = {
            let shared = self.shared();
            let shown = shared.store.extensions.iter().filter(|e| e.enabled && e.pinned);
            shown.map(|e| json!({ "id": e.id, "name": e.name, "icon": e.icon })).collect()
        };
        let is_shown = self.chrome_ready && self.shows_extensions();
        if is_shown && (self.extensions.shows_pinned || !pinned.is_empty()) {
            self.extensions.shows_pinned = !pinned.is_empty();
            self.views.eval_chrome(&format!("window.mb && window.mb.setExtensions({});", json!(pinned)));
        }
    }

    pub(super) fn pin_extension(&mut self, id: &str, pinned: bool) {
        {
            let mut shared = self.shared_mut();
            let Some(e) = shared.store.get_mut(id) else { return };
            e.pinned = pinned;
        }
        self.save_extensions();
        self.extensions_changed();
        // The panel that said that it is ready shows it too.
        if let (Some(Review::Added(_)), Some(content)) = (&self.extensions.review, self.review_content()) {
            self.show_extension_review(content);
        }
    }

    pub(super) fn show_extension_menu(&mut self, id: &str, x: f64, y: f64) {
        let Some(e) = self.shared().store.get(id).cloned() else { return };
        let text = |key: &str| i18n::t(&self.config.language, key);
        let mut rows = vec![json!({ "label": e.name, "icon": "puzzle", "disabled": true })];
        rows.push(json!({ "type": "separator" }));
        if e.options.is_some() && self.engine_switches.extensions {
            rows.push(json!({
                "label": text("extensions.options"), "icon": "settings", "action": "extensionOptions", "value": id,
            }));
        }
        let (label, action) =
            if e.pinned { ("extensions.unpin", "unpinExtension") } else { ("extensions.pin", "pinExtension") };
        rows.push(json!({ "label": text(label), "icon": "pin", "action": action, "value": id }));
        rows.push(
            json!({ "label": text("extensions.remove"), "icon": "trash", "action": "removeExtension", "value": id }),
        );
        rows.push(json!({ "type": "separator" }));
        rows.push(json!({ "label": text("extensions.manage"), "action": "manageExtensions", "value": id }));
        self.show_context_menu(x, y, json!(rows));
    }

    /// What the person chose in that menu. Returns false when it is about something else.
    pub(super) fn on_extension_menu(&mut self, action: &str, id: &str) -> bool {
        match action {
            "extensionOptions" => self.open_extension_options(id),
            "pinExtension" => self.pin_extension(id, true),
            "unpinExtension" => self.pin_extension(id, false),
            "removeExtension" if self.shared().store.get(id).is_some() => {
                self.set_review(Review::Removing(id.to_string()));
            }
            "manageExtensions" => self.open_internal_with_hash(InternalPage::Settings, "extensions"),
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------------
    // The popup
    // ------------------------------------------------------------------

    /// The list opened under its button at `x` (right edge) and `y`: popups open there too.
    pub(super) fn set_extension_corner(&mut self, x: f64, y: f64) {
        self.extensions.corner = (x, y + 6.0);
    }

    /// The person used an extension: in the list, or with its button in the toolbar at `at` (right edge,
    /// bottom).
    pub(super) fn run_extension(&mut self, id: &str, at: Option<(f64, f64)>) {
        let on = self.shared().store.get(id).filter(|e| e.enabled).cloned();
        let Some(e) = on else { return };
        if !self.engine_switches.extensions {
            // The list says that it waits for a restart.
            if let Some((x, y)) = at {
                self.open_panel(Panel::Extensions, x, y);
            }
            return;
        }
        if let Some((x, y)) = at {
            let closed = self.extensions.popup_closed.take();
            if self.views.extension_popup_id() == Some(id) {
                // The second click on the same button closes it.
                self.close_extension_popup(false);
                self.focus_active();
                return;
            }
            if closed.is_some_and(|(closed, at)| closed == id && at.elapsed() < REOPEN_GUARD) {
                return;
            }
            if !e.button && e.options.is_none() {
                self.show_extension_menu(id, x, y);
                return;
            }
        }
        if !e.button {
            self.open_extension_options(id);
            return;
        }
        // The one before counts among the views, and would be gone when the new one looks for its tab.
        self.views.end_extension_popup();
        let tab = self.tabs.active_id().and_then(|tab| self.views.site_tab_place(tab));
        let site = tab.as_ref().filter(|_| e.per_site).and_then(|(address, _)| extensions::site_pattern(address));
        let script = extensions::popup_script(&PopupTarget { tab, site }, e.options.as_deref());
        let url = e.page_url(extensions::GATE);
        let send = self.extension_events();
        self.hide_overlay();
        self.extensions.popup += 1;
        (self.extensions.popup_left, self.extensions.popup_asking, self.extensions.popup_stays) = (None, false, None);
        let corner = at.map_or(self.extensions.corner, |(x, y)| (x, y + 6.0));
        let popup = self.extensions.popup;
        let report = move |signal| send(ExtensionEvent::Popup(popup, signal));
        if let Err(e) = self.views.open_extension_popup(&url, &script, corner, report) {
            tracing::error!("could not open the popup of an extension: {e}");
        }
        self.chrome_dirty = true;
    }

    /// Returns whether one was open. `left`: only because it lost the keyboard.
    pub(super) fn close_extension_popup(&mut self, left: bool) -> bool {
        let Some(id) = self.views.extension_popup_id().map(str::to_string) else { return false };
        let closed = self.views.close_extension_popup(left);
        if closed {
            self.extensions.popup_closed = left.then(|| (id, Instant::now()));
            self.chrome_dirty = true;
        }
        closed
    }

    fn on_extension_popup(&mut self, signal: PopupSignal) {
        match signal {
            PopupSignal::Size(width, height) => self.views.size_extension_popup(width, height),
            // While a question is open somebody looks after it already.
            PopupSignal::Left if self.extensions.popup_asking => {}
            PopupSignal::Left => self.extensions.popup_left = Some(Instant::now() + POPUP_LEFT_WAIT),
            PopupSignal::Ask => {
                if let Some(tab) = self.tabs.active_id() {
                    self.views.ask_in_extension_popup(tab);
                }
            }
            PopupSignal::Asked => self.views.on_extension_popup_asked(),
            PopupSignal::Nothing => {
                if let Some(id) = self.views.extension_popup_id().map(str::to_string) {
                    self.close_extension_popup(false);
                    self.open_extension_options(&id);
                }
            }
            PopupSignal::Closed => {
                if self.close_extension_popup(false) {
                    self.focus_active();
                }
            }
            PopupSignal::Open(url) => {
                self.close_extension_popup(false);
                if let Some(site) = extensions::website(&url) {
                    self.open_tab(&site, Placement::AfterActive);
                } else {
                    // The page of the extension itself says this, or its background through it.
                    self.on_extension_page_wanted(&url, &url, true);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Updates
    // ------------------------------------------------------------------

    pub(super) fn set_extension_auto_update(&mut self, on: bool) {
        {
            let mut shared = self.shared_mut();
            shared.store.auto_update = on;
            shared.plan_check(Instant::now());
        }
        self.save_extensions();
        self.extensions_changed();
    }

    pub(super) fn update_extensions(&mut self) {
        if !self.has_extensions() || self.shared().checking.is_some() {
            return;
        }
        let known: Vec<(String, Origin, String)> = {
            let mut shared = self.shared_mut();
            shared.checking = Some(self.number);
            shared.next_check = None;
            // A version that waits for an answer, or that the engine refused, is not fetched again.
            let version = |e: &Extension| match (shared.waiting.get(&e.id), shared.failed.get(&e.id)) {
                (Some(new), _) => new.details.version.clone(),
                (None, Some(failed)) => failed.clone(),
                (None, None) => e.version.clone(),
            };
            let from_stores = shared.store.extensions.iter().filter(|e| e.origin.is_store());
            from_stores.map(|e| (e.id.clone(), e.origin, version(e))).collect()
        };
        self.extensions_changed();
        let (found, done) = (self.extension_events(), self.extension_events());
        let started = install::spawn_updates(
            known,
            self.extensions_dir(),
            self.config.language.clone(),
            move |prepared| found(ExtensionEvent::Found(Box::new(prepared))),
            move |answered| done(ExtensionEvent::Checked(answered)),
        );
        if started.is_err() {
            self.on_extensions_checked(false);
        }
    }

    fn on_extension_update(&mut self, new: Prepared) {
        let asks_for_more = {
            let shared = self.shared();
            // The person can have put a file or a folder in its place while this one was on its way.
            let old = shared.store.get(&new.id).filter(|e| e.origin == new.origin);
            let old = old.filter(|e| manifest::is_newer(&new.details.version, &e.version));
            old.map(|old| !manifest::new_rights(&old.rights, &new.details.rights).is_empty())
        };
        let Some(asks_for_more) = asks_for_more else {
            new.discard(); // removed, replaced or updated meanwhile
            return;
        };
        if asks_for_more {
            let older = self.shared_mut().waiting.insert(new.id.clone(), new);
            if let Some(older) = older {
                older.discard();
            }
            self.extensions_changed();
        } else {
            self.put_extension(new);
            self.sync_extensions();
        }
    }

    fn on_extensions_checked(&mut self, answered: bool) {
        {
            let mut shared = self.shared_mut();
            shared.checking = None;
            if answered {
                shared.store.last_check = unix_now();
                shared.plan_check(Instant::now());
            } else {
                shared.next_check = shared.store.auto_update.then(|| Instant::now() + RETRY_CHECK);
            }
        }
        if answered {
            self.save_extensions();
        }
        self.extensions_changed();
    }

    /// The popup lost the keyboard a moment ago. It closes when the person went somewhere else, and
    /// stays for a question of the engine, also while the keyboard comes back from it.
    fn see_why_popup_left(&mut self, now: Instant) {
        let asked = self.extensions.popup_asking;
        self.extensions.popup_left = None;
        self.extensions.popup_asking = platform::is_asking(&self.views.window);
        if self.extensions.popup_asking {
            self.extensions.popup_left = Some(now + POPUP_LEFT_WAIT);
        } else if asked {
            self.extensions.popup_stays = Some(now + POPUP_STAYS);
            self.views.focus_extension_popup();
        } else if self.extensions.popup_stays.is_none_or(|until| now >= until) {
            self.close_extension_popup(true);
        }
    }

    /// Timers. Returns when to come back.
    pub(super) fn tick_extensions(&mut self, now: Instant) -> Option<Instant> {
        let (is_late, is_due) = {
            let shared = self.shared();
            let mine = shared.answer_by.filter(|_| shared.syncing == Some(self.number));
            (mine.is_some_and(|at| now >= at), shared.next_check.is_some_and(|at| now >= at))
        };
        if is_late {
            self.give_up_answer();
        }
        if is_due {
            self.update_extensions();
        }
        if self.extensions.popup_left.is_some_and(|at| now >= at) {
            self.see_why_popup_left(now);
        }
        let popup = self.views.drop_closed_extension_popup(now);
        let (next_check, answer_by) = {
            let shared = self.shared();
            (shared.next_check, shared.answer_by.filter(|_| shared.syncing == Some(self.number)))
        };
        // The answer would go with the view through which the engine was asked.
        let helper = if answer_by.is_none() { self.views.drop_idle_site_helper(now) } else { None };
        [next_check, answer_by, self.extensions.popup_left, popup, helper].into_iter().flatten().min()
    }

    // ------------------------------------------------------------------
    // Restart
    // ------------------------------------------------------------------

    /// Close every window and open the browser again with the same tabs.
    pub(super) fn restart_for_extensions(&mut self) {
        self.relaunch |= self.has_extensions() && self.extensions_need_restart();
    }

    /// The event loop closes every window and starts the program again when this is true.
    pub fn take_relaunch(&mut self) -> bool {
        std::mem::take(&mut self.relaunch)
    }

    /// What a restart would stop: the person should know before.
    fn restart_interrupts(&self) -> bool {
        self.windows.borrow_mut().set_downloads(self.number, self.downloads.borrow().active_count());
        self.windows.borrow().downloads() > 0 || private_mode::open_windows() > 0
    }

    // ------------------------------------------------------------------
    // What is shown
    // ------------------------------------------------------------------

    fn extensions_changed(&mut self) {
        self.show_extensions_again();
        self.tell_windows(News::Extensions);
    }

    fn show_extensions_again(&mut self) {
        self.chrome_dirty = true;
        self.overlay.data_changed(PanelKind::Extensions);
        self.send_pinned_extensions();
        for tab in self.tabs_showing(InternalPage::Settings) {
            self.send_extensions(tab, Capability::Settings);
        }
    }

    fn show_review(&mut self) {
        if let Some(content) = self.review_content() {
            self.extensions.review_since = Some(Instant::now());
            self.show_extension_review(content);
        }
    }

    /// Data of the panel that adds an extension.
    fn review_content(&self) -> Option<serde_json::Value> {
        let shared = self.shared();
        let known = |id: &str| {
            let e = shared.store.get(id)?;
            Some(json!({ "id": e.id, "name": e.name, "icon": e.icon, "hasPopup": e.button, "pinned": e.pinned }))
        };
        let (state, mut content) = match self.extensions.review.as_ref()? {
            Review::Loading => ("loading", json!({})),
            Review::Asking(prepared, update) => {
                let d = &prepared.details;
                // What the version from before could not do is said first.
                let old = shared.store.get(&prepared.id);
                let added = old.map(|old| manifest::grants(&manifest::new_rights(&old.rights, &d.rights), false));
                let content = json!({
                    "name": d.name,
                    "version": d.version,
                    "icon": d.icon,
                    "grants": d.grants,
                    "added": added.unwrap_or_default(),
                    "notes": d.notes,
                    "origin": prepared.origin,
                    "update": update,
                });
                ("asking", content)
            }
            Review::Adding(id, _) => ("adding", known(id)?),
            Review::Added(id) => ("added", known(id)?),
            Review::Removing(id) => ("removing", known(id)?),
            Review::Failed(key) => ("failed", json!({ "error": key })),
        };
        content["panel"] = json!("extensionAdd");
        content["state"] = json!(state);
        content["restart"] = json!(self.extensions_need_restart());
        content["interrupts"] = json!(self.restart_interrupts());
        Some(content)
    }

    /// Data of the list under the button in the toolbar.
    pub(super) fn extensions_content(&self) -> serde_json::Value {
        let shared = self.shared();
        let on = shared.store.extensions.iter().filter(|e| e.enabled);
        let items: Vec<serde_json::Value> = on
            .map(|e| {
                json!({
                    "id": e.id,
                    "name": e.name,
                    "icon": e.icon,
                    "popup": e.button,
                    "options": e.options.is_some(),
                    "pinned": e.pinned,
                })
            })
            .collect();
        json!({
            "panel": "extensions",
            "appearance": self.appearance_payload(),
            "items": items,
            "isEmpty": shared.store.is_empty(),
            "restart": self.extensions_need_restart(),
            "interrupts": self.restart_interrupts(),
        })
    }

    pub(super) fn send_extensions(&self, tab: TabId, cap: Capability) {
        let shared = self.shared();
        let item = |e: &Extension| {
            let is_stuck = self.engine_switches.extensions && shared.is_stuck(e);
            json!({
                "id": e.id,
                "name": e.name,
                "description": e.description,
                "version": e.version,
                // As it is, also when the engine didn't do what the person wants.
                "enabled": e.enabled != is_stuck,
                "stuck": is_stuck,
                "origin": e.origin,
                "icon": e.icon,
                "grants": e.grants,
                "options": e.enabled && self.engine_switches.extensions && e.options.is_some(),
                "waiting": shared.waiting.contains_key(&e.id),
                "refused": shared.refused.contains(&e.id),
            })
        };
        let state = json!({
            "type": "extensions",
            "items": shared.store.extensions.iter().map(item).collect::<Vec<_>>(),
            "restart": self.extensions_need_restart(),
            "interrupts": self.restart_interrupts(),
            "checking": shared.checking.is_some(),
            "autoUpdate": shared.store.auto_update,
        });
        self.send_to_page(tab, cap, &state);
    }

    /// The open page is about an extension that the browser does not have yet.
    pub(super) fn offers_extension(&self, url: &str) -> bool {
        self.shows_extensions()
            && extensions::store_item(url).is_some_and(|item| self.shared().store.get(&item.id).is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, command: i32, children: Vec<ExtensionMenuItem>) -> ExtensionMenuItem {
        ExtensionMenuItem { label: label.into(), command, enabled: true, checked: None, children }
    }

    #[test]
    fn entries_of_extensions_fit_a_menu_with_one_level() {
        let one = menu_row(&item("Block element", 49000, Vec::new()));
        assert_eq!((one["action"].as_str(), one["value"].as_str()), (Some("extensionItem"), Some("49000")));
        assert!(one.get("submenu").is_none());

        let choice = ExtensionMenuItem { checked: Some(true), enabled: false, ..item("On", 5, Vec::new()) };
        let tree = item(
            "Name",
            1,
            vec![item("First", 2, Vec::new()), item("More", 3, vec![item("Deep", 4, Vec::new())]), choice],
        );
        let row = menu_row(&tree);
        let rows: Vec<(&str, &str)> = row["submenu"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["label"].as_str().unwrap(), r["value"].as_str().unwrap()))
            .collect();
        assert_eq!(rows, [("First", "2"), ("More › Deep", "4"), ("On", "5")]);
        assert_eq!(row["submenu"][2]["checked"], true);
        assert_eq!(row["submenu"][2]["disabled"], true);
        // Only what can be chosen is passed on to the engine.
        assert_eq!(tree.commands(), [2, 4, 5]);
    }

    /// A list with one extension that the engine has, and a newer version of it.
    fn shared_with_update() -> Shared {
        let made = |version: &str| Prepared {
            id: "a".repeat(32),
            origin: Origin::ChromeStore,
            dir: PathBuf::from(version),
            details: manifest::Details { version: version.into(), ..Default::default() },
            compat_file: None,
            mark: String::new(),
        };
        let mut shared = Shared::default();
        shared.store.put(made("1"));
        let e = &mut shared.store.extensions[0];
        (e.loaded, e.in_engine, e.pinned) = (Some("1".into()), true, true);
        let old = shared.store.put(made("2")).unwrap();
        shared.before.insert(old.id.clone(), old);
        shared
    }

    #[test]
    fn a_version_that_the_engine_refuses_leaves_the_one_before() {
        let id = "a".repeat(32);
        let mut shared = shared_with_update();
        shared.store.extensions[0].enabled = false; // the person's choice from meanwhile
        assert_eq!(shared.take_back(&id), Some("2".into()), "its files go");
        let e = shared.store.get(&id).unwrap();
        assert_eq!((e.version.as_str(), e.dir.clone(), e.loaded.as_deref()), ("1", "1".into(), Some("1")));
        assert!(e.pinned && !e.enabled && !shared.store.is_out_of_date());
        assert_eq!(shared.failed.get(&id).map(String::as_str), Some("2"), "it is not fetched every day");
        assert_eq!(shared.take_back(&id), None, "there is only one");
    }

    #[test]
    fn files_stay_until_the_engine_has_left_them() {
        let id = "a".repeat(32);
        let mut shared = shared_with_update();
        shared.gone.push(("b".repeat(32), "other".into()));
        assert_eq!(shared.let_go(&id), [PathBuf::from("1")]);
        assert_eq!((shared.let_go(&id).len(), shared.gone.len()), (0, 1), "the other one is still there");
        // A newer one came while the engine was reading "2": it may have that, so "1" is read again.
        let mut shared = shared_with_update();
        shared.gone.push((id.clone(), "between".into()));
        shared.take_back(&id);
        assert!(shared.store.is_out_of_date());
        assert_eq!(shared.let_go(&id), [PathBuf::from("between")]);
        // Added again before the engine let it go: the folder in use stays.
        let dir = shared.store.remove(&id).unwrap();
        shared.gone.extend([(id.clone(), dir.clone()), (id.clone(), "2-again".into())]);
        shared.store.extensions.push(Extension { id: id.clone(), dir: "2-again".into(), ..Default::default() });
        assert_eq!(shared.let_go(&id), [dir]);
    }

    #[test]
    fn a_choice_that_did_not_reach_the_engine_is_said() {
        let mut shared = shared_with_update();
        let e = Extension { enabled: false, ..shared.store.extensions[0].clone() };
        assert!(!shared.is_stuck(&e), "the engine has said nothing yet");
        shared.runs.insert(e.id.clone(), true);
        assert!(shared.is_stuck(&e), "it runs on");
        shared.syncing = Some(1);
        assert!(!shared.is_stuck(&e), "the change is on its way");
        shared.syncing = None;
        shared.runs.insert(e.id.clone(), false);
        assert!(!shared.is_stuck(&e));
    }

    #[test]
    fn newer_versions_are_looked_for_once_a_day() {
        let now = Instant::now();
        let mut state = Shared::default();
        state.plan_check(now);
        assert_eq!(state.next_check, None, "without extensions there is no timer");

        let mut store = ExtensionStore::default();
        store.extensions.push(extensions::Extension {
            enabled: true,
            origin: Origin::ChromeStore,
            ..Default::default()
        });
        state.store = store;
        state.plan_check(now);
        let wait = state.next_check.unwrap() - now;
        assert!(
            wait >= Duration::from_secs(updater::STARTUP_DELAY_SECS) && wait < Duration::from_secs(60),
            "never at the start: {wait:?}"
        );

        state.store.last_check = unix_now();
        state.plan_check(now);
        assert!(state.next_check.unwrap() - now > Duration::from_secs(23 * 3600));
        // A clock that was wrong must not stop it for good.
        state.store.last_check = i64::MAX;
        state.plan_check(now);
        assert!(state.next_check.unwrap() - now <= Duration::from_secs(24 * 3600));

        let changes: [fn(&mut ExtensionStore); 3] =
            [|s| s.auto_update = false, |s| s.extensions[0].enabled = false, |s| s.extensions[0].origin = Origin::File];
        for change in changes {
            let mut other = Shared { store: state.store.clone(), ..Default::default() };
            change(&mut other.store);
            other.plan_check(now);
            assert_eq!(other.next_check, None);
        }
    }
}
