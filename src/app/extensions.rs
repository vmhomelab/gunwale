//! Extensions: what the person asks for, what the engine has, and what the panels show.
//!
//! `crate::extensions` holds the rules and does the work on files; here they meet the web views.
//! Everything the engine is asked answers through the event loop, one step after the other.
//!
//! The normal windows have one list, one engine and one folder ([`Shared`]). A question, a popup and a
//! panel belong to the window where they are.

use std::cell::{Ref, RefCell, RefMut};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::overlay::PanelKind;
use super::windows::News;
use super::{Browser, UserEvent};
use crate::extensions::install::{self, InstallError, Prepared, Source};
use crate::extensions::sync::{EngineSync, Question, Todo};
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
    /// Whether the list is on the disk. The number is that of the question ([`Question`]).
    Saved(u64, bool),
    /// The extensions that the engine has (id, on).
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
            Self::Saved(..) | Self::Listed(..) | Self::Stepped(..) | Self::Checked(_) | Self::Popup(..) => {}
        }
    }
}

/// What the panel that adds an extension shows.
#[derive(Debug)]
enum Review {
    Loading,
    /// The person has to agree. With the folder of the one that is there already, whose place it takes.
    Asking(Box<Prepared>, Option<PathBuf>),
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

/// What becomes of the extensions after a factory reset. The list on the disk has to know of it in any case:
/// one that is still in there would come back with the next start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Forgets {
    /// There can be none here.
    Never,
    /// They are on their way out: [`Browser::clear_step_done`] hears whether that worked.
    Soon,
    /// The same, but the engine runs none of them now, and forgets what they saved at its next start.
    Later,
}

/// What every normal window has in common.
#[derive(Default)]
struct Shared {
    /// The list, and what the engine has of it.
    sync: EngineSync,
    /// New versions that may do more than the ones before: the person has to agree.
    waiting: HashMap<String, Prepared>,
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
        let shared = Shared { sync: EngineSync::new(ExtensionStore::load_lazy(path)), ..Shared::default() };
        Self { shared: Rc::new(RefCell::new(shared)), ..Self::default() }
    }

    /// For another window of the same profile.
    pub fn beside(other: &Self) -> Self {
        Self { shared: Rc::clone(&other.shared), ..Self::default() }
    }

    pub fn wants_engine(&self) -> bool {
        self.shared.borrow().sync.has_engine()
    }
}

impl Shared {
    /// When to look for newer versions: once a day, and never right at the start.
    fn plan_check(&mut self, now: Instant) {
        let store = &self.sync.store;
        let wanted = store.auto_update && store.extensions.iter().any(|e| e.enabled && e.origin.is_store());
        self.next_check = wanted.then(|| {
            let due = store.last_check.saturating_add(UPDATE_INTERVAL_SECS).saturating_sub(unix_now());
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
        self.shared().sync.needs_restart()
    }

    /// Called once for each window, when its first tabs are open.
    pub(super) fn start_extensions(&mut self) {
        // The other windows find everything done, and one of them may hold files that wait for an answer.
        if !self.has_extensions() || !self.leads() {
            return;
        }
        let (root, file) = (self.extensions_dir(), self.paths.extensions_file());
        // No list beside a file of it: it could not be read, and nobody knows which folders are used.
        let is_lost = self.shared().sync.store == ExtensionStore::default()
            && (file.exists() || crate::config::set_aside(&file).exists());
        let left = if root.exists() && !is_lost {
            extensions::leftovers(&root, &self.shared().sync.store.folders())
        } else {
            Vec::new()
        };
        let todo = self.shared_mut().sync.wake(left);
        self.carry_out(todo);
        let is_out_of_date = {
            let mut shared = self.shared_mut();
            if shared.sync.has_engine() {
                shared.plan_check(Instant::now());
            }
            shared.sync.has_engine() && shared.sync.store.is_out_of_date()
        };
        if is_out_of_date {
            self.sync_extensions();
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
            shared.sync.leave(self.number)
        };
        if was_syncing {
            self.tell_windows(News::Extensions);
        }
    }

    /// Another window changed something.
    pub(super) fn follow_extensions(&mut self) {
        self.close_lost_extension_pages();
        self.show_extensions_again();
        let todo = self.shared_mut().sync.resume(self.number, Instant::now());
        if let Some(todo) = todo {
            self.carry_out(todo);
        }
        self.tell_review();
        self.tell_reset();
    }

    fn extensions_dir(&self) -> PathBuf {
        self.paths.data_dir.join(extensions::EXTENSIONS_DIR)
    }

    /// The list as it goes to the disk. None: there is no file, as before the first extension.
    fn list_for_disk(&self) -> Option<Vec<u8>> {
        let shared = self.shared();
        let store = &shared.sync.store;
        (*store != ExtensionStore::default()).then(|| serde_json::to_vec_pretty(store).unwrap_or_default())
    }

    fn save_extensions(&self) {
        if !self.has_extensions() {
            return;
        }
        let path = self.paths.extensions_file();
        self.storage.send(match self.list_for_disk() {
            Some(bytes) => Job::SaveFile { path, bytes },
            None => Job::RemoveFile { path },
        });
    }

    /// Whether the list is on the disk as it is now, once what was sent there before is done.
    fn ask_disk(&self, told: impl FnOnce(bool) + Send + 'static) {
        let (path, wanted) = (self.paths.extensions_file(), self.list_for_disk());
        self.storage.send(Job::CheckFile { path, wanted, respond: Box::new(told) });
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
            ExtensionEvent::Saved(asked, ok) => self.on_sync_answer(asked, |sync, now| sync.on_saved(ok, now)),
            ExtensionEvent::Listed(asked, known) => {
                self.on_sync_answer(asked, |sync, now| sync.on_list(known, now));
            }
            ExtensionEvent::Stepped(asked, step, ok) => {
                self.on_sync_answer(asked, |sync, now| sync.on_step(step, ok, now));
            }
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
        } else if self.extensions_need_restart() && self.shared().sync.store.get(&item.id).is_some_and(|e| e.enabled) {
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
        let known = self.shared().sync.store.get(&item.id).is_some();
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
            Ok(prepared) => match self.place_for(&prepared.id) {
                Ok(installed) => Review::Asking(Box::new(prepared), installed),
                Err(full) => {
                    prepared.discard();
                    full
                }
            },
            Err(e) => Review::Failed(e.key()),
        });
        self.show_review();
    }

    /// The folder of the extension with this id that is there now, if any. An error when there is no room for a
    /// new one.
    fn place_for(&self, id: &str) -> Result<Option<PathBuf>, Review> {
        let shared = self.shared();
        match shared.sync.store.get(id) {
            Some(installed) => Ok(Some(installed.dir.clone())),
            None if shared.sync.store.is_full() => Err(Review::Failed("full")),
            None => Ok(None),
        }
    }

    /// Show the question about a new version that may do more.
    pub(super) fn review_extension_update(&mut self, id: &str) {
        let waiting = self.shared_mut().waiting.remove(id);
        let Some(prepared) = waiting else { return };
        let installed = self.shared().sync.store.get(id).map(|e| e.dir.clone());
        self.set_review(Review::Asking(Box::new(prepared), installed));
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
            Some(Review::Asking(prepared, shown)) => {
                // Another window can have added or changed one while this question was on the screen.
                let installed = match self.place_for(&prepared.id) {
                    Ok(installed) => installed,
                    Err(full) => {
                        prepared.discard();
                        self.set_review(full);
                        return;
                    }
                };
                if installed != shown {
                    // The answer was about something else: the person sees first whose place it takes.
                    self.extensions.review = Some(Review::Asking(prepared, installed));
                    self.show_review();
                    return;
                }
                let (id, dir) = (prepared.id.clone(), prepared.dir.clone());
                self.put_extension(*prepared);
                self.shared_mut().sync.enable(&id, true);
                self.extensions.review = Some(Review::Adding(id, dir));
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

    /// `sync_extensions` comes after it.
    fn put_extension(&mut self, prepared: Prepared) {
        {
            let mut shared = self.shared_mut();
            if let Some(older) = shared.waiting.remove(&prepared.id) {
                older.discard();
            }
            shared.sync.put(prepared);
            shared.plan_check(Instant::now());
        }
        self.extensions_changed();
    }

    // ------------------------------------------------------------------
    // The engine
    // ------------------------------------------------------------------

    /// Make the engine match the list ([`EngineSync`]). It answers through [`ExtensionEvent`].
    fn sync_extensions(&mut self) {
        let todo = self.shared_mut().sync.start(self.number, Instant::now());
        self.carry_out(todo);
    }

    /// A website opens: see once whether the engine still has what it should.
    pub(super) fn check_extensions_once(&mut self) {
        if self.engine_switches.extensions && self.shared().sync.is_unasked() {
            self.sync_extensions();
        }
    }

    /// The answer to question `asked`. One that comes too late says nothing: the engine did it after all, and the
    /// next look at its list tells.
    fn on_sync_answer(&mut self, asked: u64, answer: impl FnOnce(&mut EngineSync, Instant) -> Todo) {
        let todo = {
            let sync = &mut self.shared_mut().sync;
            sync.is_open(asked, self.number).then(|| answer(sync, Instant::now()))
        };
        if let Some(todo) = todo {
            self.carry_out(todo);
        }
    }

    fn carry_out(&mut self, todo: Todo) {
        if todo.save {
            self.save_extensions();
        }
        self.remove_folders(todo.folders);
        if let Some((asked, question)) = todo.ask {
            self.ask_for_sync(asked, question);
        }
        if todo.is_over {
            self.on_sync_over();
        }
    }

    fn ask_for_sync(&mut self, asked: u64, question: Question) {
        let send = self.extension_events();
        if question == Question::Saved {
            self.ask_disk(move |ok| send(ExtensionEvent::Saved(asked, ok)));
            return;
        }
        let view = match self.views.site_profile() {
            Ok(view) => view,
            Err(e) => {
                tracing::error!("the extensions can't be reached: {e}");
                let todo = self.shared_mut().sync.on_unreachable(Instant::now());
                self.carry_out(todo);
                return;
            }
        };
        match question {
            Question::Saved => {}
            Question::List => {
                platform::list_extensions(view, move |known| send(ExtensionEvent::Listed(asked, known)));
            }
            Question::Step(step) => {
                platform::change_extension(view, step.clone(), move |ok| {
                    send(ExtensionEvent::Stepped(asked, step, ok));
                });
            }
        }
    }

    /// The engine and the list are as equal as they get now.
    fn on_sync_over(&mut self) {
        self.tell_review();
        self.extensions_changed();
        self.tell_reset();
    }

    /// What waits here for the engine goes on, also when another window asked it: the page of a store, and the
    /// panel that says how it went.
    fn tell_review(&mut self) {
        if !self.shared().sync.is_idle() {
            return;
        }
        if let Some(tab) = self.extensions.store_tab.take()
            && self.tabs.get(tab).is_some_and(|t| extensions::store_item(&t.url).is_some())
        {
            self.reload_view(tab);
        }
        let Some(Review::Adding(id, dir)) = &self.extensions.review else { return };
        let review = {
            let sync = &self.shared().sync;
            // Without an engine for them it waits for the restart.
            let is_ready = |e: &Extension| e.enabled && e.dir == *dir && !(e.is_due() && sync.has_engine());
            match sync.store.get(id).is_some_and(is_ready) {
                true => Review::Added(id.clone()),
                false if sync.has_disk_failed() => Review::Failed("disk"),
                // The one from before is still there. The next start tries again.
                false if sync.has_engine() && sync.is_removing(id) => Review::Failed("busy"),
                false => Review::Failed("refused"),
            }
        };
        self.extensions.review = Some(review);
        self.show_review();
    }

    /// Only what lies in our own folder: the list is a file that somebody can change.
    fn remove_folders(&self, folders: impl IntoIterator<Item = PathBuf>) {
        let root = self.extensions_dir();
        folders.into_iter().filter(|dir| dir.parent() == Some(&root)).for_each(install::remove_folder);
    }

    /// The factory reset goes on when the extensions are gone, or can't go. An engine that runs none of them
    /// forgets them at its next start: then the list only has to say so.
    fn tell_reset(&mut self) {
        let (is_over, ok) = {
            let sync = &self.shared().sync;
            (sync.is_idle(), !sync.has_disk_failed() && (sync.store.removed.is_empty() || !sync.has_engine()))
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
            if !shared.sync.enable(id, enabled) {
                return;
            }
            if enabled {
                // It missed the newer versions while it was off.
                shared.sync.store.last_check = 0;
            }
            shared.plan_check(Instant::now());
        }
        self.close_lost_extension_pages();
        self.sync_extensions();
        self.extensions_changed();
    }

    /// The pages of an extension go with it.
    fn close_lost_extension_pages(&mut self) {
        let is_on = |id: &str| self.shared().sync.store.get(id).is_some_and(|e| e.enabled);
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
                shared.sync.remove(id);
                if let Some(waiting) = shared.waiting.remove(id) {
                    waiting.discard();
                }
            }
            shared.plan_check(Instant::now());
        }
        self.close_lost_extension_pages();
        self.sync_extensions();
        self.extensions_changed();
    }

    /// The browser is reset to how it came.
    pub(super) fn remove_all_extensions(&mut self) -> Forgets {
        if !self.has_extensions() {
            return Forgets::Never;
        }
        let ids: Vec<String> = self.shared().sync.store.extensions.iter().map(|e| e.id.clone()).collect();
        {
            let sync = &mut self.shared_mut().sync;
            (sync.store.auto_update, sync.store.last_check) = (true, 0);
            sync.touch();
        }
        // Before the first answer can come.
        self.extensions.reset_waits = true;
        self.take_out(&ids);
        let sync = &self.shared().sync;
        if sync.has_engine() || sync.store.removed.is_empty() { Forgets::Soon } else { Forgets::Later }
    }

    pub(super) fn open_extension_options(&mut self, id: &str) {
        let url = self.shared().sync.store.get(id).and_then(|e| Some(e.page_url(e.options.as_deref()?)));
        let Some(url) = url else { return };
        self.hide_overlay();
        self.open_extension_page(&url);
    }

    /// Show a page of an extension in a tab, the same one if it is open already.
    fn open_extension_page(&mut self, url: &str) {
        let id = extensions::id_in_url(url);
        let is_on = id.is_some_and(|id| self.shared().sync.store.get(id).is_some_and(|e| e.enabled));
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
        let wanted = self.shared().sync.store.tab_to_open(url, source, by_person);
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
            let shown = shared.sync.store.extensions.iter().filter(|e| e.enabled && e.pinned);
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
            let Some(e) = shared.sync.store.get_mut(id) else { return };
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
        let Some(e) = self.shared().sync.store.get(id).cloned() else { return };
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
            "removeExtension" if self.shared().sync.store.get(id).is_some() => {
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
        let on = self.shared().sync.store.get(id).filter(|e| e.enabled).cloned();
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
            shared.sync.store.auto_update = on;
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
            let version = |e: &Extension| match (shared.waiting.get(&e.id), shared.sync.failed_version(&e.id)) {
                (Some(new), _) => new.details.version.clone(),
                (None, Some(failed)) => failed.to_string(),
                (None, None) => e.version.clone(),
            };
            // One that is off waits until it is on again: the engine wouldn't take a new version of it.
            let from_stores = shared.sync.store.extensions.iter().filter(|e| e.enabled && e.origin.is_store());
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
            let old = shared.sync.store.get(&new.id).filter(|e| e.origin == new.origin);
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
                shared.sync.store.last_check = unix_now();
                shared.plan_check(Instant::now());
            } else {
                shared.next_check = shared.sync.store.auto_update.then(|| Instant::now() + RETRY_CHECK);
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
            let answer_by = shared.sync.deadline(self.number);
            (answer_by.is_some_and(|at| now >= at), shared.next_check.is_some_and(|at| now >= at))
        };
        if is_late {
            tracing::warn!("the engine doesn't answer about the extensions");
            let todo = self.shared_mut().sync.give_up(now);
            self.carry_out(todo);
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
            (shared.next_check, shared.sync.deadline(self.number))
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
            let e = shared.sync.store.get(id)?;
            Some(json!({ "id": e.id, "name": e.name, "icon": e.icon, "hasPopup": e.button, "pinned": e.pinned }))
        };
        let (state, mut content) = match self.extensions.review.as_ref()? {
            Review::Loading => ("loading", json!({})),
            Review::Asking(prepared, _) => {
                let d = &prepared.details;
                let old = shared.sync.store.get(&prepared.id);
                // A signature, or the same folder: else it only has the id or the name of the one that is there.
                let is_same = |old: &Extension| prepared.is_signed || old.dir == prepared.dir;
                let content = json!({
                    "name": d.name,
                    "version": d.version,
                    "icon": d.icon,
                    "grants": d.grants,
                    // What the version from before could not do is said first.
                    "added": old.map(|old| manifest::new_grants(&old.rights, &d.rights)).unwrap_or_default(),
                    "notes": d.notes,
                    "origin": prepared.origin,
                    "installed": old.map(|old| json!({
                        "name": old.name,
                        "version": old.version,
                        "origin": old.origin,
                        "isSame": is_same(old),
                    })),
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
        let on = shared.sync.store.extensions.iter().filter(|e| e.enabled);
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
            "isEmpty": shared.sync.store.is_empty(),
            "restart": self.extensions_need_restart(),
            "interrupts": self.restart_interrupts(),
        })
    }

    pub(super) fn send_extensions(&self, tab: TabId, cap: Capability) {
        let shared = self.shared();
        let item = |e: &Extension| {
            let is_stuck = shared.sync.is_stuck(e);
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
                "refused": shared.sync.is_refused(&e.id),
            })
        };
        let state = json!({
            "type": "extensions",
            "items": shared.sync.store.extensions.iter().map(item).collect::<Vec<_>>(),
            "restart": self.extensions_need_restart(),
            "interrupts": self.restart_interrupts(),
            "checking": shared.checking.is_some(),
            "autoUpdate": shared.sync.store.auto_update,
        });
        self.send_to_page(tab, cap, &state);
    }

    /// The open page is about an extension that the browser does not have yet.
    pub(super) fn offers_extension(&self, url: &str) -> bool {
        self.shows_extensions()
            && extensions::store_item(url).is_some_and(|item| self.shared().sync.store.get(&item.id).is_none())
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
        state.sync.store = store;
        state.plan_check(now);
        let wait = state.next_check.unwrap() - now;
        assert!(
            wait >= Duration::from_secs(updater::STARTUP_DELAY_SECS) && wait < Duration::from_secs(60),
            "never at the start: {wait:?}"
        );

        state.sync.store.last_check = unix_now();
        state.plan_check(now);
        assert!(state.next_check.unwrap() - now > Duration::from_secs(23 * 3600));
        // A clock that was wrong must not stop it for good.
        state.sync.store.last_check = i64::MAX;
        state.plan_check(now);
        assert!(state.next_check.unwrap() - now <= Duration::from_secs(24 * 3600));

        let changes: [fn(&mut ExtensionStore); 3] =
            [|s| s.auto_update = false, |s| s.extensions[0].enabled = false, |s| s.extensions[0].origin = Origin::File];
        for change in changes {
            let mut other = Shared { sync: EngineSync::new(state.sync.store.clone()), ..Default::default() };
            change(&mut other.sync.store);
            other.plan_check(now);
            assert_eq!(other.next_check, None);
        }
    }
}
