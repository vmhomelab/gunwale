//! Keeps the engine in step with the list of extensions, one question after the other.
//!
//! The engine has a list of its own in its profile, and answers late or never. The person goes on meanwhile,
//! windows close, and the browser can end at any moment. This module only decides: [`Todo`] says what is to be
//! done, `app/extensions.rs` does it and brings the answers back. The rules that hold at every moment:
//!
//! * Neither the engine nor the saved list has a folder that is not on the disk any more.
//! * What it gets is in the saved list before, together with the version that worked until then.
//! * What it was asked to take is told to go when the person removes it.
//!
//! The test at the end of this file tries them against made-up days in which everything happens at once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{EngineStep, Extension, ExtensionStore, install::Prepared};

/// The engine is asked again after its steps, in case one of them left something to do.
const MAX_ROUNDS: u8 = 3;
/// An answer that takes longer than this never comes: the view through which the engine was asked can close
/// meanwhile. Its list is there at once, and reading a large extension takes some seconds.
const LIST_LIMIT: Duration = Duration::from_secs(10);
const STEP_LIMIT: Duration = Duration::from_secs(45);
/// How often it is asked again then.
const ENGINE_TRIES: u8 = 2;

/// What has to be answered before the next step. Each question gets a number, which comes back with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Is the list on the disk as it is now? It was sent there right before ([`EngineSync::on_saved`]).
    Saved,
    /// Which extensions does the engine have ([`EngineSync::on_list`])?
    List,
    /// Did it do this ([`EngineSync::on_step`])?
    Step(EngineStep),
}

/// What is to be done now, in this order.
#[derive(Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct Todo {
    /// Write the list to the disk.
    pub save: bool,
    /// Folders that nobody uses any more.
    pub folders: Vec<PathBuf>,
    pub ask: Option<(u64, Question)>,
    /// Nothing is on its way any more: show how it went.
    pub is_over: bool,
}

/// The question that is open.
#[derive(Debug, Clone, Copy)]
struct Open {
    number: u64,
    /// The window through which it was asked. It gets the answer.
    window: u32,
    /// When it is given up.
    by: Instant,
}

/// The list, and what is known of the engine. One for all windows of the profile.
#[derive(Debug, Default)]
pub struct EngineSync {
    pub store: ExtensionStore,
    /// The engine was started with extensions.
    engine: bool,
    open: Option<Open>,
    /// Counts the questions: an answer that comes after all is not about the last one.
    asked: u64,
    /// Something changed meanwhile, or the window of the question closed.
    again: bool,
    /// The engine was asked at least once since the start.
    synced: bool,
    rounds: u8,
    steps: VecDeque<EngineStep>,
    /// The last look at the list of the engine led to something.
    did_step: bool,
    /// How many questions were given up since the engine was last up to date.
    given_up: u8,
    /// The list is not on the disk as it is here.
    unsaved: bool,
    /// New versions that were never on the disk, and those of the list that is on its way there now.
    fresh: HashSet<String>,
    being_saved: HashSet<String>,
    /// With the open question everything is done.
    ending: bool,
    /// The disk took no list the last time. Until it does, the engine gets nothing new.
    disk_failed: bool,
    /// Whether each extension of the list runs, as the engine said it last since the start.
    runs: HashMap<String, bool>,
    /// Versions that the engine refused. They are not fetched again.
    failed: HashMap<String, String>,
    /// The engine refused these, and there was no version before.
    refused: HashSet<String>,
    /// Folders of versions that nobody goes back to. The engine may use them.
    gone: Vec<(String, PathBuf)>,
    /// Folders that the engine has left. The list on the disk may still name them.
    free: Vec<PathBuf>,
    /// Folders that an earlier run left behind. The engine may use one of them until it matches the list.
    leftovers: Vec<PathBuf>,
}

impl EngineSync {
    /// `store` as the last run left it. The engine starts with extensions when that wants it.
    pub fn new(store: ExtensionStore) -> Self {
        Self { engine: store.wants_engine(), store, ..Self::default() }
    }

    pub fn has_engine(&self) -> bool {
        self.engine
    }

    /// There are extensions, but the engine was started without them.
    pub fn needs_restart(&self) -> bool {
        self.store.has_enabled() && !self.engine
    }

    /// Whether the engine still has to be asked for the first time.
    pub fn is_unasked(&self) -> bool {
        self.engine && !self.synced
    }

    /// Nothing is on its way, and nothing waits for it.
    pub fn is_idle(&self) -> bool {
        self.open.is_none() && !self.again
    }

    /// The person's choice has not reached the engine, although nothing is on its way any more. One that is off
    /// counts as running for as long as the engine has not said otherwise: it may never have answered. So does
    /// a removed one with the same id that is still there.
    pub fn is_stuck(&self, e: &Extension) -> bool {
        let may_run = e.runs || self.is_removing(&e.id);
        let is_as_wanted = if e.enabled { self.runs.get(&e.id) != Some(&false) } else { !may_run };
        self.engine && self.open.is_none() && !is_as_wanted
    }

    /// The engine doesn't take it at all.
    pub fn is_refused(&self, id: &str) -> bool {
        self.refused.contains(id)
    }

    /// The version that the engine refused last, if there was one before that works.
    pub fn failed_version(&self, id: &str) -> Option<&str> {
        self.failed.get(id).map(String::as_str)
    }

    pub fn has_disk_failed(&self) -> bool {
        self.disk_failed
    }

    /// Whether `number` is the question that is open, and `window` the one that has to go on with it.
    pub fn is_open(&self, number: u64, window: u32) -> bool {
        self.open.is_some_and(|open| (open.number, open.window) == (number, window))
    }

    /// When the open question of `window` is given up.
    pub fn deadline(&self, window: u32) -> Option<Instant> {
        self.open.filter(|open| open.window == window).map(|open| open.by)
    }

    // ------------------------------------------------------------------
    // What the person does. `start` comes after it.
    // ------------------------------------------------------------------

    pub fn put(&mut self, new: Prepared) {
        let id = new.id.clone();
        self.refused.remove(&id);
        self.failed.remove(&id);
        let spare = self.store.put(new);
        self.gone.extend(spare.into_iter().map(|dir| (id.clone(), dir)));
        self.fresh.insert(id);
        self.unsaved = true;
    }

    pub fn remove(&mut self, id: &str) {
        let folders = self.store.remove(id);
        self.gone.extend(folders.into_iter().map(|dir| (id.to_string(), dir)));
        self.refused.remove(id);
        self.failed.remove(id);
        self.runs.remove(id);
        self.fresh.remove(id);
        self.unsaved = true;
    }

    /// Something of the list changed that the engine doesn't care for. `start` writes it down.
    pub fn touch(&mut self) {
        self.unsaved = true;
    }

    /// The engine still has one with this id that the person removed.
    pub fn is_removing(&self, id: &str) -> bool {
        self.store.removed.iter().any(|removed| removed == id)
    }

    /// Returns whether there is such an extension.
    pub fn enable(&mut self, id: &str, on: bool) -> bool {
        let Some(e) = self.store.get_mut(id) else { return false };
        e.enabled = on;
        self.refused.remove(id);
        self.unsaved = true;
        true
    }

    /// At the start of the browser, before anything else. `leftovers`: folders that are not in the list. With an
    /// engine that is out of date `start` comes next.
    pub fn wake(&mut self, leftovers: Vec<PathBuf>) -> Todo {
        self.unsaved |= self.engine && self.store.renew_compat();
        if !self.store.is_certain() || (self.engine && self.store.is_out_of_date()) {
            self.leftovers = leftovers;
            return Todo::default();
        }
        Todo { save: std::mem::take(&mut self.unsaved), folders: leftovers, ..Todo::default() }
    }

    // ------------------------------------------------------------------
    // Questions and answers
    // ------------------------------------------------------------------

    /// Make the engine match the list, now or after what is on its way.
    pub fn start(&mut self, window: u32, now: Instant) -> Todo {
        if self.open.is_some() {
            self.again = true;
            return Todo { save: self.unsaved, ..Todo::default() };
        }
        self.begin(window, now)
    }

    fn begin(&mut self, window: u32, now: Instant) -> Todo {
        (self.again, self.ending, self.rounds, self.disk_failed) = (false, false, 0, false);
        self.steps.clear();
        if !self.engine {
            // It reads the list at the next start.
            self.leave_unused();
            return self.finish(window, now);
        }
        // On the disk before the engine has it: an end right after that must not leave one behind, or running, that
        // the list doesn't know.
        for e in self.store.extensions.iter_mut().filter(|e| e.enabled && !(e.in_engine && e.runs)) {
            (e.in_engine, e.runs) = (true, true);
            self.unsaved = true;
        }
        if self.unsaved { self.save(window, now) } else { self.look(window, now) }
    }

    fn save(&mut self, window: u32, now: Instant) -> Todo {
        self.being_saved.extend(self.fresh.drain());
        Todo { save: true, ask: self.ask(Question::Saved, LIST_LIMIT, window, now), ..Todo::default() }
    }

    fn ask(&mut self, question: Question, limit: Duration, window: u32, now: Instant) -> Option<(u64, Question)> {
        self.asked += 1;
        self.open = Some(Open { number: self.asked, window, by: now + limit });
        Some((self.asked, question))
    }

    fn look(&mut self, window: u32, now: Instant) -> Todo {
        (self.synced, self.did_step) = (true, false);
        self.rounds += 1;
        Todo { ask: self.ask(Question::List, LIST_LIMIT, window, now), ..Todo::default() }
    }

    /// The window of the open question, which is answered now.
    fn close(&mut self) -> u32 {
        self.open.take().map_or(0, |open| open.window)
    }

    /// Whether the list is on the disk, as it was when that was asked.
    pub fn on_saved(&mut self, ok: bool, now: Instant) -> Todo {
        let window = self.close();
        self.disk_failed = !ok;
        let new = std::mem::take(&mut self.being_saved);
        let folders = if ok {
            self.release()
        } else {
            self.undo(new);
            Vec::new()
        };
        if self.again {
            // It is an older one already.
            return self.begin(window, now).with(folders);
        }
        self.unsaved = !ok;
        if std::mem::take(&mut self.ending) || !self.engine {
            return Todo { folders, is_over: true, ..Todo::default() };
        }
        // Also without the new ones: what the person removed must not run on.
        self.look(window, now).with(folders)
    }

    /// Folders that neither the engine nor the list on the disk has any more.
    fn release(&mut self) -> Vec<PathBuf> {
        let used = self.store.folders();
        std::mem::take(&mut self.free).into_iter().filter(|dir| !used.contains(dir)).collect()
    }

    /// What can't be written down isn't given to the engine: after an end nobody would know of it.
    fn undo(&mut self, new: HashSet<String>) {
        for id in new {
            // Also one that came on top of it meanwhile.
            self.fresh.remove(&id);
            let folders = match self.store.take_back(&id) {
                Some(new) => new.own_folder().into_iter().collect(),
                // The engine may have one with this id from before. Is it unknown there, the next look says so.
                None => self.store.remove(&id),
            };
            self.free.extend(folders);
        }
    }

    /// The extensions that the engine has (id, on), or `None` when it can't tell.
    pub fn on_list(&mut self, known: Option<Vec<(String, bool)>>, now: Instant) -> Todo {
        let window = self.close();
        let Some(known) = known else { return self.finish(window, now) };
        let has = |id: &str| known.iter().any(|(known, _)| known == id);
        let before = self.store.removed.len();
        self.store.removed.retain(|id| has(id));
        self.unsaved |= self.store.removed.len() != before;
        for e in self.store.extensions.iter_mut().filter(|e| !e.enabled && e.is_in_engine() && !has(&e.id)) {
            // Off, and not there: when it is turned on, it is as a new one.
            (e.in_engine, e.loaded, e.again) = (false, None, false);
            self.unsaved = true;
        }
        let of_list = known.iter().filter(|(id, _)| self.store.get(id).is_some());
        self.runs = of_list.cloned().collect();
        for e in &mut self.store.extensions {
            // One that is on runs in a moment, and that is written down already: see `begin`.
            let runs = self.runs.get(&e.id).is_some_and(|runs| *runs) || (e.enabled && e.runs);
            self.unsaved |= std::mem::replace(&mut e.runs, runs) != runs;
        }
        let let_go: Vec<String> = self.gone.iter().map(|(id, _)| id.clone()).filter(|id| !has(id)).collect();
        let_go.iter().for_each(|id| self.let_go(id));
        self.steps = self.store.plan(&known).into();
        self.next(window, now)
    }

    /// The engine did `step`, or couldn't.
    pub fn on_step(&mut self, step: EngineStep, ok: bool, now: Instant) -> Todo {
        let window = self.close();
        self.unsaved = true;
        match step {
            EngineStep::Add { id, dir } => self.on_added(&id, &dir, ok),
            EngineStep::Remove { id } if ok => {
                self.store.removed.retain(|r| *r != id);
                self.let_go(&id);
            }
            // It stays among the removed ones, and is asked for again. A new one with its id waits for that: it
            // would get what the person was told is deleted.
            EngineStep::Remove { .. } => {}
            EngineStep::Enable { id, on } if ok => {
                if let Some(e) = self.store.get_mut(&id) {
                    e.runs = on;
                }
                self.runs.insert(id, on);
            }
            // The list of the engine still says how it is: see `is_stuck`.
            EngineStep::Enable { .. } => {}
        }
        self.next(window, now)
    }

    fn on_added(&mut self, id: &str, dir: &PathBuf, ok: bool) {
        let Some(e) = self.store.get_mut(id) else { return };
        if e.dir != *dir {
            // It was changed again while the engine was reading it.
            if let Some(old) = e.previous.as_mut().filter(|old| old.dir == *dir) {
                match (ok, &old.loaded) {
                    (true, _) => old.loaded = Some(old.version.clone()),
                    // It never worked: nobody goes back to it.
                    (false, None) => {
                        let old = e.previous.take().and_then(|old| old.own_folder());
                        self.gone.extend(old.map(|dir| (id.to_string(), dir)));
                    }
                    (false, Some(_)) => {}
                }
            }
            return;
        }
        if ok {
            let before = self.store.accept(id);
            self.gone.extend(before.map(|dir| (id.to_string(), dir)));
            self.let_go(id);
            return;
        }
        let Some(new) = self.store.take_back(id) else {
            if let Some(e) = self.store.get_mut(id) {
                e.enabled = false;
            }
            self.refused.insert(id.to_string());
            return;
        };
        tracing::warn!("the engine keeps the version before of {id}");
        self.failed.insert(new.id.clone(), new.version.clone());
        self.free.extend(new.own_folder());
    }

    /// The engine has none of the folders that were in use for `id`, but at most the one of the list.
    fn let_go(&mut self, id: &str) {
        let (free, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.gone).into_iter().partition(|(gone, _)| gone == id);
        self.gone = rest;
        self.free.extend(free.into_iter().map(|(_, dir)| dir));
    }

    /// Without the engine: let go of versions that it never saw. The others stay for the next start.
    fn leave_unused(&mut self) {
        let store = &self.store;
        let may_have =
            |id: &str| store.removed.iter().any(|r| r == id) || store.get(id).is_some_and(Extension::is_in_engine);
        let ids: Vec<String> = self.gone.iter().map(|(id, _)| id.clone()).filter(|id| !may_have(id)).collect();
        ids.iter().for_each(|id| self.let_go(id));
    }

    /// Whether the step still is what the person wants. The queue is as old as the last list of the engine.
    fn is_wanted(&self, step: &EngineStep) -> bool {
        let of_list = |id: &str| self.store.get(id).filter(|_| !self.is_removing(id));
        match step {
            EngineStep::Add { id, dir } => {
                let is_saved = !self.disk_failed && !self.fresh.contains(id);
                is_saved && of_list(id).is_some_and(|e| e.enabled && e.in_engine && e.runs && e.dir == *dir)
            }
            EngineStep::Enable { id, on: true } => {
                !self.disk_failed && of_list(id).is_some_and(|e| e.enabled && e.runs)
            }
            EngineStep::Enable { id, on: false } => of_list(id).is_some_and(|e| !e.enabled),
            EngineStep::Remove { id } => self.is_removing(id),
        }
    }

    /// The next step, or another look when there is none left.
    fn next(&mut self, window: u32, now: Instant) -> Todo {
        while let Some(step) = self.steps.pop_front() {
            if self.is_wanted(&step) {
                self.did_step = true;
                return Todo { ask: self.ask(Question::Step(step), STEP_LIMIT, window, now), ..Todo::default() };
            }
        }
        // The engine keeps an extension off that was off before it got a new version, for one.
        if self.did_step && self.rounds < MAX_ROUNDS { self.look(window, now) } else { self.finish(window, now) }
    }

    /// Nobody can be asked: there is no view for it.
    pub fn on_unreachable(&mut self, now: Instant) -> Todo {
        let window = self.close();
        self.finish(window, now)
    }

    /// The open question was never answered. The next one goes through a view that is there now.
    pub fn give_up(&mut self, now: Instant) -> Todo {
        let window = self.close();
        if std::mem::take(&mut self.ending) {
            if self.again {
                // Something new came meanwhile. It has its own tries.
                return self.begin(window, now);
            }
            // Everything else is done, and the disk says nothing: asking again and again would never end.
            self.disk_failed = true;
            return Todo { is_over: true, ..Todo::default() };
        }
        self.given_up += 1;
        if self.given_up <= ENGINE_TRIES { self.begin(window, now) } else { self.finish(window, now) }
    }

    fn finish(&mut self, window: u32, now: Instant) -> Todo {
        self.steps.clear();
        if self.again {
            return self.begin(window, now);
        }
        if self.engine && !self.store.is_out_of_date() {
            self.given_up = 0;
        }
        if self.engine && self.store.is_certain() {
            self.free.append(&mut self.leftovers);
        }
        if self.unsaved && !self.disk_failed {
            // No folder goes before the list on the disk has forgotten it.
            self.ending = true;
            return self.save(window, now);
        }
        let folders = if self.unsaved { Vec::new() } else { self.release() };
        Todo { save: self.unsaved, folders, is_over: true, ..Todo::default() }
    }

    /// `window` closes. Returns whether another one has to go on ([`resume`](Self::resume)).
    pub fn leave(&mut self, window: u32) -> bool {
        let was_asking = self.open.is_some_and(|open| open.window == window);
        if was_asking {
            self.open = None;
            self.again = true;
        }
        was_asking
    }

    /// Go on with what another window left.
    pub fn resume(&mut self, window: u32, now: Instant) -> Option<Todo> {
        (self.open.is_none() && self.again).then(|| self.start(window, now))
    }
}

impl Todo {
    fn with(mut self, folders: Vec<PathBuf>) -> Self {
        self.folders.extend(folders);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Origin, manifest::Details};
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    const IDS: [&str; 3] =
        ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccccccccccccccc"];

    fn package(id: &str, version: u32) -> Prepared {
        let details = Details { name: "Name".into(), version: version.to_string(), ..Details::default() };
        Prepared {
            id: id.into(),
            origin: Origin::ChromeStore,
            dir: format!("{}{version}", &id[..1]).into(),
            details,
            compat_file: None,
            mark: String::new(),
            is_signed: true,
        }
    }

    type Answer = Box<dyn FnOnce(&mut EngineSync, Instant) -> Todo>;

    /// The engine and the disk as they are, and a person who does anything at any time.
    struct World {
        sync: EngineSync,
        now: Instant,
        /// `extensions.json`.
        file: String,
        folders: BTreeSet<PathBuf>,
        /// What the engine has: the folder, and whether it runs.
        engine: BTreeMap<String, (PathBuf, bool)>,
        /// The engine takes none of these.
        bad: BTreeSet<PathBuf>,
        asked: Option<(u64, Question)>,
        /// The person's last word: the versions since it was added, and whether it is on.
        wish: BTreeMap<String, (Vec<u32>, bool)>,
        /// Removed by the person, while the engine still has what they saved.
        stale: BTreeSet<String>,
        disk_is_full: bool,
        /// The disk was full once: then a new version can be missing.
        lost: bool,
        /// The engine does what it can, every time.
        calm: bool,
        window: u32,
        seed: u64,
        versions: u32,
        log: Vec<String>,
    }

    impl World {
        fn new(seed: u64) -> Self {
            let mut store = ExtensionStore::default();
            // One is there from the start, or the engine would run without extensions.
            store.put(package(IDS[2], 0));
            let mut world = Self {
                sync: EngineSync::default(),
                now: Instant::now(),
                file: serde_json::to_string(&store).unwrap(),
                folders: ["c0".into()].into(),
                engine: BTreeMap::new(),
                bad: BTreeSet::new(),
                asked: None,
                wish: [(IDS[2].to_string(), (vec![0], true))].into(),
                stale: BTreeSet::new(),
                disk_is_full: false,
                lost: false,
                calm: false,
                window: 1,
                seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
                versions: 0,
                log: Vec::new(),
            };
            world.begin();
            world
        }

        fn below(&mut self, n: u64) -> u64 {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            (self.seed >> 11) % n
        }

        fn say(&mut self, what: String) {
            self.log.push(what);
        }

        fn fail(&self, what: &str) -> ! {
            panic!("{what}\nengine {:?}\nlist {:#?}\n{}", self.engine, self.sync.store, self.log.join("\n"));
        }

        /// The start of the browser.
        fn begin(&mut self) {
            let store: ExtensionStore = serde_json::from_str(&self.file).unwrap();
            let used = store.folders();
            self.sync = EngineSync::new(store);
            self.asked = None;
            let left = self.folders.iter().filter(|dir| !used.contains(*dir)).cloned().collect();
            let todo = self.sync.wake(left);
            self.carry_out(todo);
            if self.sync.has_engine() && self.sync.store.is_out_of_date() {
                self.start();
            }
        }

        fn start(&mut self) {
            let todo = self.sync.start(self.window, self.now);
            self.carry_out(todo);
        }

        fn carry_out(&mut self, todo: Todo) {
            self.say(format!("    {todo:?}"));
            if todo.save && !self.disk_is_full {
                self.file = serde_json::to_string(&self.sync.store).unwrap();
            }
            for dir in todo.folders {
                if self.engine.values().any(|(used, _)| *used == dir) {
                    self.fail(&format!("the engine still has {dir:?}"));
                }
                if !self.folders.remove(&dir) {
                    self.fail(&format!("{dir:?} goes twice"));
                }
            }
            if todo.ask.is_some() && std::mem::replace(&mut self.asked, todo.ask).is_some() {
                self.fail("two questions at once");
            }
        }

        /// The engine does what it was asked, and says how it went.
        fn answer(&mut self) -> Option<Answer> {
            let (number, question) = self.asked.take()?;
            assert!(self.sync.is_open(number, self.window) && !self.sync.is_open(number + 1, self.window));
            let answer: Answer = match question {
                Question::Saved => {
                    let on_disk: ExtensionStore = serde_json::from_str(&self.file).unwrap();
                    let ok = on_disk == self.sync.store;
                    Box::new(move |sync, now| sync.on_saved(ok, now))
                }
                Question::List => {
                    let known = self.engine.iter().map(|(id, (_, on))| (id.clone(), *on)).collect();
                    let known = (self.calm || self.below(30) > 0).then_some(known);
                    Box::new(move |sync, now| sync.on_list(known, now))
                }
                Question::Step(step) => {
                    let fails = !self.calm && self.below(20) == 0;
                    let ok = match &step {
                        EngineStep::Add { id, dir } => {
                            if !self.folders.contains(dir) {
                                self.fail("the engine gets a folder that is gone");
                            }
                            let saved: ExtensionStore = serde_json::from_str(&self.file).unwrap();
                            let knows = |e: &Extension| e.in_engine && (e.dir == *dir || e.previous.is_some());
                            if !saved.get(id).is_some_and(knows) && !saved.removed.contains(id) {
                                self.fail("the engine gets one that the saved list doesn't know");
                            }
                            // Not one that was on its way when it was removed: the engine is told right after.
                            let is_of_now = |(versions, _): &(Vec<u32>, bool)| {
                                versions.iter().any(|v| dir.as_os_str() == format!("{}{v}", &id[..1]).as_str())
                            };
                            if self.stale.contains(id) && self.wish.get(id).is_some_and(is_of_now) {
                                self.fail("a new one gets what the removed one had saved");
                            }
                            let is_good = !self.bad.contains(dir);
                            if is_good {
                                let on = self.engine.get(id).is_none_or(|(_, on)| *on);
                                self.engine.insert(id.clone(), (dir.clone(), on));
                            }
                            is_good
                        }
                        EngineStep::Remove { id } => {
                            let ok = !fails && self.engine.remove(id).is_some();
                            if ok {
                                self.stale.remove(id);
                            }
                            ok
                        }
                        EngineStep::Enable { id, on } => {
                            !fails && self.engine.get_mut(id).map(|(_, runs)| *runs = *on).is_some()
                        }
                    };
                    self.say(format!("  the engine: {step:?} {ok}"));
                    Box::new(move |sync, now| sync.on_step(step, ok, now))
                }
            };
            Some(answer)
        }

        fn person(&mut self) {
            let id = IDS[self.below(3) as usize];
            match self.below(8) {
                0..4 => {
                    self.versions += 1;
                    let new = package(id, self.versions);
                    if self.below(3) == 0 {
                        self.bad.insert(new.dir.clone());
                    }
                    self.say(format!(
                        "adds {} {}",
                        new.dir.display(),
                        if self.bad.contains(&new.dir) { "(bad)" } else { "" }
                    ));
                    self.folders.insert(new.dir.clone());
                    let is_on = self.sync.store.get(id).is_none_or(|e| e.enabled);
                    let wish = self.wish.entry(id.into()).or_insert((Vec::new(), true));
                    wish.0.push(self.versions);
                    wish.1 = is_on;
                    self.sync.put(new);
                }
                4..6 => {
                    self.say(format!("removes {id}"));
                    self.wish.remove(id);
                    if self.engine.contains_key(id) {
                        self.stale.insert(id.into());
                    }
                    self.sync.remove(id);
                }
                _ => {
                    let on = self.below(2) == 0;
                    self.say(format!("turns {id} {on}"));
                    if !self.sync.enable(id, on) {
                        return;
                    }
                    self.wish.entry(id.into()).and_modify(|wish| wish.1 = on);
                }
            }
            self.start();
        }

        fn anything(&mut self) {
            match self.below(20) {
                0..6 => self.person(),
                6..15 => {
                    if let Some(answer) = self.answer() {
                        self.now += Duration::from_millis(50);
                        let todo = answer(&mut self.sync, self.now);
                        self.carry_out(todo);
                    }
                }
                15 => {
                    // The view closes with the question. The engine can have done it all the same.
                    if self.below(2) == 0 {
                        drop(self.answer());
                    }
                    self.asked = None;
                    if let Some(at) = self.sync.deadline(self.window) {
                        self.say("gives up".into());
                        self.now = at;
                        let todo = self.sync.give_up(self.now);
                        self.carry_out(todo);
                    }
                }
                16 => {
                    self.say("another window goes on".into());
                    if self.below(2) == 0 {
                        drop(self.answer());
                    }
                    self.asked = None;
                    let has_to = self.sync.leave(self.window);
                    self.window += 1;
                    let todo = self.sync.resume(self.window, self.now);
                    if has_to && todo.is_none() {
                        self.fail("nobody goes on");
                    }
                    self.carry_out(todo.unwrap_or_default());
                }
                17 => {
                    self.say("the browser ends".into());
                    if self.below(2) == 0 {
                        drop(self.answer());
                    }
                    self.forget_what_was_not_saved();
                    self.begin();
                }
                _ => {
                    self.disk_is_full = self.lost && self.below(4) == 0;
                    self.say(format!("disk full: {}", self.disk_is_full));
                }
            }
            self.look();
        }

        /// After an end the list on the disk is what the person sees.
        fn forget_what_was_not_saved(&mut self) {
            let saved: ExtensionStore = serde_json::from_str(&self.file).unwrap();
            if saved != self.sync.store {
                self.lost = true;
            }
            // One that is in the list as before was never removed.
            self.stale.retain(|id| saved.removed.contains(id) || saved.get(id).is_none());
        }

        /// What holds at every moment.
        fn look(&mut self) {
            if !self.sync.is_idle() && self.sync.deadline(self.window).is_none() {
                self.fail("something waits, and nobody comes back for it");
            }
            if self.sync.has_engine() && self.sync.is_idle() {
                let runs = |e: &&Extension| self.engine.get(&e.id).is_some_and(|(_, on)| *on);
                let is_said = |e: &Extension| e.enabled || self.sync.is_stuck(e);
                if self.sync.store.extensions.iter().filter(runs).any(|e| !is_said(e)) {
                    self.fail("it runs, and the settings say that it is off");
                }
            }
            for (id, (dir, _)) in &self.engine {
                if !self.folders.contains(dir) {
                    self.fail(&format!("{dir:?} is gone, and the engine has it"));
                }
                if self.sync.store.get(id).is_none() && !self.sync.store.removed.contains(id) {
                    self.fail(&format!("nobody knows that the engine has {id}"));
                }
            }
            if self.sync.store.folders().iter().any(|dir| !self.folders.contains(dir)) {
                self.fail("the list names a folder that is gone");
            }
            let saved: ExtensionStore = serde_json::from_str(&self.file).unwrap();
            if saved.folders().iter().any(|dir| !self.folders.contains(dir)) {
                self.fail("the saved list names a folder that is gone");
            }
        }

        /// Everything gets an answer until nothing is open, and then the browser starts once more.
        fn settle(&mut self) {
            (self.disk_is_full, self.calm) = (false, true);
            for round in 0..3 {
                self.say(format!("settles {round}"));
                self.start();
                for _ in 0..80 {
                    let Some(answer) = self.answer() else { break };
                    let todo = answer(&mut self.sync, self.now);
                    self.carry_out(todo);
                    self.look();
                }
                if self.asked.is_some() || !self.sync.is_idle() {
                    self.fail("it never ends");
                }
                self.begin();
            }
        }
    }

    #[test]
    fn one_that_is_off_is_not_called_off_before_the_engine_says_so() {
        let now = Instant::now();
        let mut store = ExtensionStore::default();
        store.put(package(IDS[0], 1));
        let e = store.get_mut(IDS[0]).unwrap();
        (e.runs, e.in_engine, e.loaded) = (true, true, Some(e.version.clone()));
        // The engine started with it, and can't tell what it has: also not after it was turned off.
        let mut sync = EngineSync::new(store);
        let is_stuck = |sync: &EngineSync| sync.is_stuck(sync.store.get(IDS[0]).unwrap());
        assert!(!is_stuck(&sync), "it is on, and nothing speaks against it");
        sync.enable(IDS[0], false);
        assert!(!sync.start(1, now).is_over && !is_stuck(&sync), "it is on its way");
        assert!(!sync.on_saved(true, now).is_over && !is_stuck(&sync), "the engine is asked");
        assert!(sync.on_list(None, now).is_over && is_stuck(&sync), "it still runs");
        // The next try works.
        assert!(!sync.start(1, now).is_over);
        let todo = sync.on_list(Some(vec![(IDS[0].into(), true)]), now);
        let Some((_, Question::Step(step))) = todo.ask else { panic!("it is turned off: {todo:?}") };
        assert_eq!(step, EngineStep::Enable { id: IDS[0].into(), on: false });
        assert!(!sync.on_step(step, true, now).is_over);
        assert!(!sync.on_list(Some(vec![(IDS[0].into(), false)]), now).is_over);
        assert!(sync.on_saved(true, now).is_over && !is_stuck(&sync), "now it is off");
    }

    #[test]
    fn an_engine_or_a_disk_that_never_answers_is_left_alone() {
        for answers_saved in [false, true] {
            let mut sync = EngineSync::default();
            sync.store.put(package(IDS[0], 1));
            sync.engine = true;
            let mut now = Instant::now();
            let mut todo = sync.start(1, now);
            for questions in 0.. {
                assert!(questions < 12, "it goes on for ever");
                let Some((number, question)) = todo.ask.take() else { break };
                todo = if answers_saved && question == Question::Saved {
                    sync.on_saved(true, now)
                } else {
                    assert!(sync.is_open(number, 1) && sync.deadline(2).is_none());
                    now = sync.deadline(1).unwrap();
                    sync.give_up(now)
                };
            }
            assert!(todo.is_over && sync.is_idle() && sync.deadline(1).is_none());
            assert_eq!(sync.has_disk_failed(), !answers_saved);
        }
    }

    #[test]
    fn whatever_happens_the_engine_ends_with_what_the_list_says() {
        // Some seconds are enough for a change here; `SYNC_DAYS=200000` looks for what is rare.
        let from = |name: &str, usual: u64| std::env::var(name).ok().and_then(|n| n.parse().ok()).unwrap_or(usual);
        let (first, days) = (from("SYNC_FIRST", 0), from("SYNC_DAYS", 400));
        let (mut back, mut refused) = (0, 0);
        for seed in first..first + days {
            let mut world = World::new(seed);
            world.lost = seed % 4 == 0; // days with a full disk
            for _ in 0..40 {
                world.anything();
            }
            world.settle();
            let runs = |world: &World, id: &str| world.engine.get(id).cloned();
            for id in IDS {
                let Some(e) = world.sync.store.get(id).cloned() else {
                    if runs(&world, id).is_some() {
                        world.fail("a removed one is still there");
                    }
                    if !world.lost && world.wish.contains_key(id) {
                        world.fail("one is missing");
                    }
                    continue;
                };
                if e.enabled && runs(&world, id) != Some((e.dir.clone(), true)) {
                    world.fail("it is on, and does not run");
                }
                // An engine that starts without extensions runs none.
                if !e.enabled && world.sync.has_engine() && runs(&world, id).is_some_and(|(_, on)| on) {
                    world.fail("it is off, and runs");
                }
                if !e.enabled && !e.runs && runs(&world, id).is_some_and(|(_, on)| on) {
                    world.fail("it is off, and nobody will tell the engine");
                }
                if e.enabled && e.previous.is_some() {
                    world.fail("it still waits for an answer");
                }
                if world.lost {
                    continue;
                }
                let Some((versions, on)) = world.wish.get(id).cloned() else { world.fail("one is too many") };
                let is_good = |version: &u32| !world.bad.contains(&PathBuf::from(format!("{}{version}", &id[..1])));
                let version: u32 = e.version.parse().unwrap();
                if e.enabled {
                    // Never one that was refused, although an older one works.
                    if !is_good(&version) || !versions.contains(&version) {
                        world.fail("a bad one is on");
                    }
                    back += usize::from(versions.last() != Some(&version));
                } else if on {
                    refused += 1;
                    if versions.iter().any(is_good) && versions.len() == 1 {
                        world.fail("a good one was turned off");
                    }
                }
            }
            // Nothing is left behind on the disk.
            let used: BTreeSet<PathBuf> = world.sync.store.folders().into_iter().collect();
            if world.folders != used && world.sync.store.is_certain() {
                world.fail("folders that nobody needs");
            }
        }
        assert!(back as u64 > days / 20 && refused as u64 > days / 50, "both ways are taken: {back} {refused}");
    }
}
