//! Extensions for Chromium (Manifest V2 and V3), where the engine can run them (WebView2).
//!
//! The engine runs the extension. Everything around it is here, in Rust: finding the package in the
//! store, checking who signed it, unpacking it, telling what it may do, keeping it up to date and
//! turning it on and off.
//!
//! * No extension, no cost: without `extensions.json` nothing is read, and the engine starts with
//!   extensions off, as it always did ([`ExtensionStore::wants_engine`]).
//! * Our own pages (top bar, settings, passwords) live in a profile of the engine that has no
//!   extensions: see `platform::configure_builder`. An extension can neither see nor change them.
//! * Private windows never have extensions.
//!
//! This module decides and never touches the engine; `app/extensions.rs` does what it says.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use aes_gcm::aead::OsRng;
use aes_gcm::aead::rand_core::RngCore;
use serde::{Deserialize, Serialize};

use crate::protocol;

pub mod crx;
pub mod install;
pub mod manifest;
pub mod sync;
pub mod zip;

use manifest::Details;

/// File name under the browser's config directory.
pub const EXTENSIONS_FILE: &str = "extensions.json";
/// Folder of the unpacked extensions under the data directory.
pub const EXTENSIONS_DIR: &str = "extensions";
/// Scheme of the pages of an extension.
pub const SCHEME: &str = "chrome-extension://";
/// More than anybody uses. A damaged file must not make the list endless.
const MAX_EXTENSIONS: usize = 100;
/// Time between two automatic looks for newer versions.
pub const UPDATE_INTERVAL_SECS: i64 = 24 * 3600;

/// Where an extension comes from, which also says where its updates are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Origin {
    ChromeStore,
    EdgeStore,
    /// A package from the disk. It stays as it is.
    #[default]
    File,
    /// A folder of a developer, used where it is.
    Folder,
}

impl Origin {
    pub fn is_store(self) -> bool {
        matches!(self, Self::ChromeStore | Self::EdgeStore)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Extension {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub enabled: bool,
    pub origin: Origin,
    /// The unpacked files.
    pub dir: PathBuf,
    pub options: Option<String>,
    pub icon: Option<String>,
    pub grants: Vec<String>,
    /// See [`Details::rights`].
    pub rights: Vec<String>,
    pub button: bool,
    pub per_site: bool,
    /// It has a button of its own in the toolbar.
    pub pinned: bool,
    /// The file with [`background_script`] in its folder, and which version of it that is.
    pub compat_file: Option<String>,
    pub compat_version: u32,
    /// What that script says in front of an address it wants in a tab: see [`ExtensionStore::tab_to_open`].
    /// Nobody else knows it.
    pub mark: String,
    /// The version that the engine took, once it said so: this one works.
    pub loaded: Option<String>,
    /// The engine has to read it once more all the same.
    pub again: bool,
    /// It runs in the engine, or did when that was last known. One that is off must not at the next start.
    pub runs: bool,
    /// The engine was asked to take it, in this version or an older one, and has to be told when it goes.
    pub in_engine: bool,
    /// The version that worked until now, while it isn't known whether the engine takes this one. It is on
    /// the disk with the rest: the browser can end in between.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<Extension>>,
}

impl Extension {
    /// Whether the engine may have it. The list of an older version only knows what it took.
    pub fn is_in_engine(&self) -> bool {
        self.in_engine || self.loaded.is_some()
    }

    /// Its folder, when it is ours to delete and not the one of a developer.
    pub fn own_folder(&self) -> Option<PathBuf> {
        (self.origin != Origin::Folder).then(|| self.dir.clone())
    }

    /// The engine has to read this version.
    pub fn is_due(&self) -> bool {
        self.enabled && !self.is_loaded()
    }

    /// The engine has this version as it is on the disk now.
    fn is_loaded(&self) -> bool {
        !self.again && self.loaded.as_ref() == Some(&self.version)
    }

    /// Whether `mark` is the one of its background script, also of the version that the engine still runs.
    fn has_mark(&self, mark: &str) -> bool {
        !mark.is_empty() && (self.mark == mark || self.previous.as_ref().is_some_and(|old| old.mark == mark))
    }

    /// Address of one of its pages.
    pub fn page_url(&self, page: &str) -> String {
        format!("{SCHEME}{}/{page}", self.id)
    }
}

/// The extensions of the profile (`extensions.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExtensionStore {
    pub extensions: Vec<Extension>,
    /// Removed here, but the engine still has them in its profile. One of them can be in the list again: then
    /// the engine forgets the old one first, with everything that it saved.
    pub removed: Vec<String>,
    pub auto_update: bool,
    /// Unix time of the last look for newer versions.
    pub last_check: i64,
}

impl Default for ExtensionStore {
    fn default() -> Self {
        Self { extensions: Vec::new(), removed: Vec::new(), auto_update: true, last_check: 0 }
    }
}

/// Something the engine has to do to match the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineStep {
    Add { id: String, dir: PathBuf },
    Enable { id: String, on: bool },
    Remove { id: String },
}

impl Extension {
    /// See [`ExtensionStore::renew_compat`].
    fn renew_compat(&mut self) -> bool {
        // An older version kept less of what it may do.
        if let Ok(manifest) = manifest::load(&self.dir) {
            self.rights = manifest::rights(&manifest);
        }
        if let Some(path) = self.compat_file.as_deref().and_then(zip::safe_path) {
            if self.mark.is_empty() {
                self.mark = new_mark();
            }
            if let Err(e) = std::fs::write(self.dir.join(path), background_script(&self.mark)) {
                tracing::warn!("an extension keeps its older script: {e}");
                return false;
            }
            // The engine has the extension with the older script.
            self.again = true;
        }
        self.compat_version = COMPAT_VERSION;
        true
    }
}

impl ExtensionStore {
    /// Read the list only if there is one: a profile without extensions pays nothing.
    pub fn load_lazy(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        let mut store: Self = crate::config::load_json_or_default(path);
        store.sanitize();
        store
    }

    fn sanitize(&mut self) {
        let mut seen = HashSet::new();
        self.extensions.retain(|e| crx::is_id(&e.id) && seen.insert(e.id.clone()));
        for e in &mut self.extensions {
            // The list of an older version only knows what the engine took.
            e.in_engine = e.is_in_engine();
            e.previous = e.previous.take().filter(|old| old.id == e.id && old.previous.is_none());
        }
        let too_many = self.extensions.split_off(self.extensions.len().min(MAX_EXTENSIONS));
        self.removed.extend(too_many.into_iter().filter(|e| e.in_engine).map(|e| e.id));
        let mut seen = HashSet::new();
        self.removed.retain(|id| crx::is_id(id) && seen.insert(id.clone()));
        // Each of them was in the engine once, so there are never many.
        self.removed.truncate(10 * MAX_EXTENSIONS);
    }

    /// The folders of all versions in the list.
    pub fn folders(&self) -> HashSet<PathBuf> {
        self.extensions
            .iter()
            .flat_map(|e| [Some(&e.dir), e.previous.as_ref().map(|old| &old.dir)])
            .flatten()
            .cloned()
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// There is no room for another one: the next start would leave it out.
    pub fn is_full(&self) -> bool {
        self.extensions.len() >= MAX_EXTENSIONS
    }

    /// Whether there is one that should run.
    pub fn has_enabled(&self) -> bool {
        self.extensions.iter().any(|e| e.enabled)
    }

    /// Whether the engine has to start with extensions at all: also once more to forget the last ones.
    pub fn wants_engine(&self) -> bool {
        self.has_enabled() || !self.removed.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Extension> {
        self.extensions.iter().find(|e| e.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Extension> {
        self.extensions.iter_mut().find(|e| e.id == id)
    }

    /// Put a new version in the list. A known extension keeps its place, and whether it is on and pinned. The
    /// version that worked until now stays in [`Extension::previous`] until the engine took the new one. Returns
    /// the folders of versions that nobody goes back to.
    pub fn put(&mut self, new: install::Prepared) -> Vec<PathBuf> {
        let install::Prepared { id, origin, dir, details, compat_file, mark, .. } = new;
        let Details { name, description, version, options, icon, grants, rights, button, per_site, notes: _ } = details;
        let new = Extension {
            id,
            name,
            description,
            version,
            enabled: true,
            origin,
            dir,
            options,
            icon,
            grants,
            rights,
            button,
            per_site,
            pinned: false,
            compat_file,
            compat_version: COMPAT_VERSION,
            mark,
            loaded: None,
            again: false,
            runs: false,
            in_engine: false,
            previous: None,
        };
        let Some(e) = self.get_mut(&new.id) else {
            self.extensions.push(new);
            return Vec::new();
        };
        let mut old = std::mem::replace(e, new);
        (e.enabled, e.pinned, e.runs, e.in_engine) = (old.enabled, old.pinned, old.runs, old.is_in_engine());
        let older = old.previous.take().map(|older| *older);
        let was_asked = old.is_in_engine();
        // One that is known to work, or else the one that the engine may be reading now.
        let (kept, spare) = match older {
            Some(older) if old.loaded.is_none() && (older.loaded.is_some() || !was_asked) => (Some(older), Some(old)),
            older if was_asked => (Some(old), older),
            _ => (None, Some(old)),
        };
        // The folder of a developer has only one version.
        e.previous = kept.filter(|old| old.dir != e.dir).map(Box::new);
        spare.and_then(|old| old.own_folder()).filter(|dir| *dir != e.dir).into_iter().collect()
    }

    /// The engine took the version of the list. Returns the folder of the one before.
    pub fn accept(&mut self, id: &str) -> Option<PathBuf> {
        let e = self.get_mut(id)?;
        (e.loaded, e.again, e.runs) = (Some(e.version.clone()), false, true);
        e.previous.take()?.own_folder().filter(|dir| *dir != e.dir)
    }

    /// The version of the list can't be used: the one before takes its place again. Returns the one that goes.
    pub fn take_back(&mut self, id: &str) -> Option<Extension> {
        let e = self.get_mut(id)?;
        let mut old = *e.previous.take()?;
        (old.enabled, old.pinned, old.runs, old.in_engine) = (e.enabled, e.pinned, e.runs, true);
        // There can have been one between the two, also before the last start, that the engine took.
        old.again = true;
        Some(std::mem::replace(e, old))
    }

    /// Take an extension out. Returns its folders that are ours to delete.
    pub fn remove(&mut self, id: &str) -> Vec<PathBuf> {
        let Some(at) = self.extensions.iter().position(|e| e.id == id) else { return Vec::new() };
        let gone = self.extensions.remove(at);
        if gone.is_in_engine() && !self.removed.contains(&gone.id) {
            self.removed.push(gone.id.clone());
        }
        [gone.own_folder(), gone.previous.and_then(|old| old.own_folder())].into_iter().flatten().collect()
    }

    /// Give the extensions the background script of this version of the browser. The engine reads the
    /// ones that change again. Returns whether the list changed.
    pub fn renew_compat(&mut self) -> bool {
        let mut changed = false;
        for e in self.extensions.iter_mut().filter(|e| e.compat_version != COMPAT_VERSION) {
            changed |= e.renew_compat();
            if let Some(old) = &mut e.previous {
                old.renew_compat();
            }
        }
        changed
    }

    /// Whether the engine has to be told something. It keeps what it has between two starts, so
    /// this is mostly false, and then no web view is needed for it.
    pub fn is_out_of_date(&self) -> bool {
        !self.removed.is_empty() || self.extensions.iter().any(|e| e.is_due() || (e.runs && !e.enabled))
    }

    /// Whether the engine can have no other folder than those of the list.
    pub fn is_certain(&self) -> bool {
        self.removed.is_empty() && self.extensions.iter().all(|e| !e.is_in_engine() || e.is_loaded())
    }

    /// What is left to do when the engine has the extensions `known` (id, on). The engine also names
    /// a few of its own, which are none of our business.
    pub fn plan(&self, known: &[(String, bool)]) -> Vec<EngineStep> {
        let known: BTreeMap<&str, bool> = known.iter().map(|(id, on)| (id.as_str(), *on)).collect();
        let mut steps: Vec<EngineStep> = self
            .removed
            .iter()
            .filter(|id| known.contains_key(id.as_str()))
            .map(|id| EngineStep::Remove { id: id.clone() })
            .collect();
        for e in &self.extensions {
            let id = e.id.clone();
            match known.get(id.as_str()) {
                // One with this id goes first. The next look at the list comes back to it.
                Some(_) if self.removed.contains(&id) => {}
                Some(true) if !e.enabled => steps.push(EngineStep::Enable { id, on: false }),
                _ if e.is_due() => steps.push(EngineStep::Add { id, dir: e.dir.clone() }),
                Some(false) if e.enabled => steps.push(EngineStep::Enable { id, on: true }),
                None if e.enabled => steps.push(EngineStep::Add { id, dir: e.dir.clone() }),
                _ => {}
            }
        }
        steps
    }

    /// The tab to open when `source` asked for one with `url`, an address of an extension.
    ///
    /// The engine names the open website as the source also when the hidden part of an extension
    /// opens a tab, and says that nobody clicked. So `compat.js` asks for the gate instead, with the
    /// mark of the extension, where the tab goes, and the address. That may be a website too, which a
    /// page could not open without a click.
    ///
    /// Without the mark it is a website that asks, or a developer's folder, where our script is not.
    /// Chromium lets no website open such a page with data of its own choice: it gets the page
    /// without the query and the fragment, and only after a click.
    pub fn tab_to_open(&self, url: &str, source: &str, by_person: bool) -> Option<WantedTab> {
        let id = id_in_url(url)?;
        let e = self.get(id).filter(|e| e.enabled)?;
        if let Some(asked) = url.strip_prefix(&e.page_url(GATE)).and_then(|rest| rest.strip_prefix('#')) {
            let (mark, asked) = asked.split_once(',')?;
            let (place, address) = asked.split_once(',')?;
            let address = percent_encoding::percent_decode_str(address).decode_utf8().ok()?;
            if !e.has_mark(mark) {
                return None;
            }
            let url = website(&address).or_else(|| (id_in_url(&address) == Some(id)).then(|| address.into_owned()))?;
            let place = match place {
                "0" => TabPlace::Behind,
                "1" => TabPlace::Front,
                _ => TabPlace::OpenOne,
            };
            return Some(WantedTab { url, place });
        }
        if id_in_url(source) == Some(id) {
            return Some(WantedTab { url: url.to_string(), place: TabPlace::OpenOne });
        }
        let page = url.split(['?', '#']).next().filter(|_| by_person || e.compat_file.is_none())?;
        Some(WantedTab { url: page.to_string(), place: TabPlace::OpenOne })
    }
}

/// A tab that an extension wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedTab {
    pub url: String,
    pub place: TabPlace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabPlace {
    /// The page on screen stays there.
    Behind,
    Front,
    /// In the tab that has the page already, if there is one.
    OpenOne,
}

/// Where the extensions of a store are.
pub const CHROME_STORE: &str = "https://chromewebstore.google.com/category/extensions";
pub const EDGE_STORE: &str = "https://microsoftedge.microsoft.com/addons/";

/// An extension in one of the two stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreItem {
    pub origin: Origin,
    pub id: String,
}

/// The extension that a page of a store is about.
pub fn store_item(url: &str) -> Option<StoreItem> {
    // Called for every change of the top bar: leave quickly.
    let rest = url.strip_prefix("https://")?;
    let (origin, path) = [
        ("chromewebstore.google.com/detail/", Origin::ChromeStore),
        ("chrome.google.com/webstore/detail/", Origin::ChromeStore),
        ("microsoftedge.microsoft.com/addons/detail/", Origin::EdgeStore),
    ]
    .into_iter()
    .find_map(|(start, origin)| Some((origin, rest.strip_prefix(start)?)))?;
    let path = path.split(['?', '#']).next()?;
    // `/detail/<name>/<id>` or only `/detail/<id>`, and then maybe the tab of the page.
    let id = path.split('/').take(2).find(|part| crx::is_id(part))?;
    Some(StoreItem { origin, id: id.to_string() })
}

/// The extension that the engine wants to download by itself, for a button of a store. The address
/// it uses leads nowhere, so this must never become a download.
pub fn engine_request(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let query = rest.split_once('?')?.1;
    let id = query.split('&').find_map(|part| part.strip_prefix("x=id%3D"))?.split('%').next()?;
    (query.contains("installsource%3Dondemand") && crx::is_id(id)).then_some(id)
}

/// What the person pasted: the address of an extension in a store, or only its id.
pub fn parse_link(text: &str) -> Option<StoreItem> {
    let text = text.trim();
    if crx::is_id(text) {
        return Some(StoreItem { origin: Origin::ChromeStore, id: text.to_string() });
    }
    store_item(text).or_else(|| store_item(&format!("https://{text}")))
}

/// The address, when it is one of a website. For the engine our own pages have addresses that look like
/// one, and an extension may open none of them.
pub fn website(url: &str) -> Option<String> {
    let shown = protocol::to_display_url(url);
    (shown.starts_with("https://") || shown.starts_with("http://")).then_some(shown)
}

/// The id in the address of a page of an extension.
pub fn id_in_url(url: &str) -> Option<&str> {
    let id = url.strip_prefix(SCHEME)?.split(['/', '?', '#']).next()?;
    crx::is_id(id).then_some(id)
}

/// What the popup of an extension is about.
#[derive(Debug, Default)]
pub struct PopupTarget {
    /// The tab on screen: its address, and its place among all website tabs, oldest first. `None`
    /// without a website.
    pub tab: Option<(String, usize)>,
    /// Its match pattern, for an extension that has to ask for the site.
    pub site: Option<String>,
}

/// The pattern that covers the whole site of an address, as the permission for it is asked.
pub fn site_pattern(address: &str) -> Option<String> {
    let url = url::Url::parse(address).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    Some(format!("{}://{}/*", url.scheme(), url.host_str()?))
}

/// The page where a popup starts. See `compat.js`.
pub const GATE: &str = "manifest.json";

/// Script for the view of a popup, at the start of each of its pages.
pub fn popup_script(target: &PopupTarget, options: Option<&str>) -> String {
    let (address, order) = target.tab.as_ref().map_or(("", -1), |(address, order)| (address, *order as i64));
    let about = serde_json::json!({ "address": address, "order": order, "site": target.site, "options": options });
    format!("({COMPAT_JS})({about});")
}

const COMPAT_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/min/src/extensions/compat.js"));

/// The same script for the background of an extension, as a file of its own there.
pub fn background_script(mark: &str) -> String {
    format!("({COMPAT_JS})(null, {});\n", serde_json::json!(mark))
}

/// 128 random bits for [`Extension::mark`].
pub fn new_mark() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Raise this with every change of `compat.js`: the installed extensions get the new one.
pub const COMPAT_VERSION: u32 = 4;

/// The folders in `root` that no extension of the list uses: old versions, and what an installation
/// left behind that did not come to its end.
pub fn leftovers(root: &Path, used: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|dir| !used.contains(dir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::install::Prepared;
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccc";

    fn new(id: &str, version: &str, origin: Origin, dir: impl Into<PathBuf>) -> Prepared {
        let details = Details { name: "Name".into(), version: version.into(), ..Default::default() };
        let (id, dir) = (id.into(), dir.into());
        Prepared { id, origin, dir, details, compat_file: None, mark: String::new(), is_signed: false }
    }

    fn store_with(id: &str, loaded: bool) -> ExtensionStore {
        let mut store = ExtensionStore::default();
        store.put(new(id, "1.0", Origin::ChromeStore, "one"));
        if loaded {
            store.get_mut(id).unwrap().loaded = Some("1.0".into());
        }
        store
    }

    #[test]
    fn without_extensions_there_is_nothing_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(EXTENSIONS_FILE);
        let store = ExtensionStore::load_lazy(&file);
        assert!(store.is_empty() && !store.wants_engine() && !store.is_out_of_date());
        assert!(!file.exists(), "looking must not write");
        // The engine's own ones are left alone.
        assert_eq!(store.plan(&[(C.into(), true)]), []);
    }

    #[test]
    fn the_engine_follows_the_list() {
        let mut store = store_with(A, false);
        assert!(store.is_out_of_date() && store.wants_engine());
        let add = EngineStep::Add { id: A.into(), dir: "one".into() };
        assert_eq!(store.plan(&[]), std::slice::from_ref(&add));
        assert_eq!(store.plan(&[(A.into(), true)]), std::slice::from_ref(&add), "a new version is read again");
        store.get_mut(A).unwrap().loaded = Some("1.0".into());
        assert!(!store.is_out_of_date());
        assert_eq!(store.plan(&[(A.into(), true)]), []);
        assert_eq!(store.plan(&[]), [add], "the engine lost its profile");
        assert_eq!(store.plan(&[(A.into(), false)]), [EngineStep::Enable { id: A.into(), on: true }]);

        store.get_mut(A).unwrap().enabled = false;
        assert!(!store.wants_engine() && !store.is_out_of_date());
        assert_eq!(store.plan(&[(A.into(), true)]), [EngineStep::Enable { id: A.into(), on: false }]);
        assert_eq!(store.plan(&[(A.into(), false)]), []);
        assert_eq!(store.plan(&[]), [], "what is off is not read");

        assert_eq!(store.remove(A), [PathBuf::from("one")]);
        assert!(store.is_out_of_date() && store.wants_engine() && !store.has_enabled(), "the engine has to forget it");
        assert_eq!(store.plan(&[(A.into(), true), (C.into(), true)]), [EngineStep::Remove { id: A.into() }]);
        assert_eq!(store.plan(&[]), []);
    }

    #[test]
    fn an_update_keeps_the_choice_and_the_version_that_works() {
        let mut store = store_with(A, true);
        store.put(new(B, "5", Origin::File, "b"));
        let a = store.get_mut(A).unwrap();
        (a.enabled, a.pinned) = (false, true);
        assert!(store.put(new(A, "2.0", Origin::ChromeStore, "two")).is_empty(), "it can come back");
        let a = store.get(A).unwrap();
        assert!(a.pinned && a.in_engine);
        assert_eq!((a.version.as_str(), a.enabled, a.loaded.as_ref()), ("2.0", false, None));
        assert_eq!(
            (store.extensions[0].id.as_str(), store.extensions[0].previous.as_ref().unwrap().version.as_str()),
            (A, "1.0")
        );
        assert_eq!(store.folders(), ["one", "two", "b"].map(PathBuf::from).into());
        // Nobody knows whether the one in between works: nobody goes back to it.
        assert_eq!(store.put(new(A, "3.0", Origin::ChromeStore, "three")), [PathBuf::from("two")]);
        assert_eq!(store.get(A).unwrap().previous.as_ref().unwrap().version, "1.0");
        assert_eq!(store.take_back(A).unwrap().version, "3.0");
        let a = store.get(A).unwrap();
        assert!(a.pinned && !a.enabled && a.in_engine && a.previous.is_none());
        assert_eq!((a.version.as_str(), a.loaded.as_deref()), ("1.0", Some("1.0")));
        assert_eq!(store.take_back(A), None, "there is only one");
        // Taken, it needs the one before no more.
        store.put(new(A, "4.0", Origin::ChromeStore, "four"));
        assert_eq!((store.accept(A), store.accept(A)), (Some("one".into()), None));
        assert_eq!(store.put(new(B, "6", Origin::File, "b2")), [PathBuf::from("b")], "the engine never had it");
    }

    #[test]
    fn a_removed_extension_is_forgotten_before_it_comes_again() {
        let mut store = store_with(A, true);
        assert_eq!(store.remove(A), [PathBuf::from("one")]);
        store.put(new(A, "3.0", Origin::ChromeStore, "three"));
        assert_eq!(store.removed, [A], "what the old one saved has to go");
        assert_eq!(store.plan(&[(A.into(), true)]), [EngineStep::Remove { id: A.into() }]);
        assert!(store.get(A).unwrap().previous.is_none() && !store.get(A).unwrap().in_engine);
        // Removed once more, before the engine did anything: it still has the first one.
        store.remove(A);
        assert_eq!(store.removed, [A]);
        assert_eq!(store.plan(&[(A.into(), true)]), [EngineStep::Remove { id: A.into() }]);
    }

    #[test]
    fn the_folder_of_a_developer_is_never_ours_to_delete() {
        let mut store = ExtensionStore::default();
        store.put(new(C, "1", Origin::Folder, "work"));
        assert!(store.put(new(C, "2", Origin::Folder, "work")).is_empty());
        store.get_mut(C).unwrap().in_engine = true;
        store.put(new(C, "3", Origin::Folder, "work"));
        assert!(store.get(C).unwrap().previous.is_none(), "it has only one version");
        assert_eq!(store.accept(C), None);
        assert!(store.remove(C).is_empty() && store.removed == [C]);
        store.put(new(B, "1", Origin::File, "b"));
        store.remove(B);
        assert_eq!(store.removed, [C], "the engine never had the other one");
    }

    #[test]
    fn a_new_browser_renews_the_script_of_its_extensions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.js"), "old").unwrap();
        let mut store = ExtensionStore::default();
        for (id, file) in [(A, Some("c.js")), (B, None), (C, Some("../c.js"))] {
            store.put(Prepared { compat_file: file.map(Into::into), ..new(id, "1", Origin::File, dir.path()) });
            store.get_mut(id).unwrap().loaded = Some("1".into());
        }
        assert!(!store.renew_compat() && !store.is_out_of_date(), "it is the one of this version");
        store.extensions.iter_mut().for_each(|e| e.compat_version = 0);
        assert!(store.renew_compat());
        let mark = store.get(A).unwrap().mark.clone();
        assert_eq!(mark.len(), 32, "one from before it had any");
        assert_eq!(std::fs::read_to_string(dir.path().join("c.js")).unwrap(), background_script(&mark));
        let due: Vec<bool> = store.extensions.iter().map(Extension::is_due).collect();
        assert_eq!(due, [true, false, false]);
        // Removed before the engine read it again, it has to be forgotten there all the same.
        store.remove(A);
        assert_eq!(store.removed, [A]);
    }

    #[test]
    fn a_new_browser_reads_again_what_its_extensions_may_do() {
        let dir = tempfile::tempdir().unwrap();
        let manifest =
            r#"{"manifest_version":3,"name":"a","version":"1","content_scripts":[{"matches":["https://a.test/*"]}]}"#;
        std::fs::write(dir.path().join("manifest.json"), manifest).unwrap();
        let mut store = ExtensionStore::default();
        store.put(new(A, "1", Origin::ChromeStore, dir.path()));
        store.put(new(B, "1", Origin::ChromeStore, dir.path().join("none")));
        for e in &mut store.extensions {
            // As the version before had it: the kind of access is missing.
            (e.compat_version, e.rights) = (3, vec!["https://a.test/*".into()]);
        }
        assert!(store.renew_compat());
        assert_eq!(store.get(A).unwrap().rights, manifest::rights(&serde_json::from_str(manifest).unwrap()));
        assert_ne!(store.get(A).unwrap().rights, ["https://a.test/*"]);
        assert_eq!(store.get(B).unwrap().rights, ["https://a.test/*"], "without a manifest it is as it was");
    }

    #[test]
    fn the_list_of_an_older_version_knows_what_the_engine_has() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(EXTENSIONS_FILE);
        let many: Vec<String> = (0..105)
            .map(|n| {
                let id: String = format!("{n:032}").bytes().map(|b| char::from(b'a' + b - b'0')).collect();
                format!(r#"{{"id":"{id}","version":"1","loaded":"1","dir":"{n}"}}"#)
            })
            .collect();
        std::fs::write(&file, format!(r#"{{"extensions":[{}]}}"#, many.join(","))).unwrap();
        let store = ExtensionStore::load_lazy(&file);
        assert!(store.extensions.len() == 100 && store.extensions.iter().all(|e| e.in_engine));
        assert_eq!(store.removed.len(), 5, "what has no room is not left behind in the engine");
        let odd = format!(r#"{{"extensions":[{{"id":"{A}","previous":{{"id":"{B}","version":"1"}}}}]}}"#);
        std::fs::write(&file, odd).unwrap();
        assert!(ExtensionStore::load_lazy(&file).get(A).unwrap().previous.is_none(), "not one of another");
    }

    #[test]
    fn a_changed_file_can_not_bring_in_other_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(EXTENSIONS_FILE);
        let text =
            format!(r#"{{"extensions":[{{"id":"{A}"}},{{"id":"../x"}},{{"id":"{A}"}}],"removed":["{A}","{B}","no"]}}"#);
        std::fs::write(&file, text).unwrap();
        let store = ExtensionStore::load_lazy(&file);
        assert_eq!((store.extensions.len(), store.removed.as_slice()), (1, &[A.to_string(), B.to_string()][..]));
        assert!(store.auto_update);
    }

    #[test]
    fn pages_of_the_stores_are_recognised() {
        let id = "eimadpbcbfnmbkopoojfekhnkhdbieeh";
        for url in [
            format!("https://chromewebstore.google.com/detail/dark-reader/{id}"),
            format!("https://chromewebstore.google.com/detail/dark-reader/{id}/reviews?hl=tr"),
            format!("https://chromewebstore.google.com/detail/{id}"),
            format!("https://chrome.google.com/webstore/detail/dark-reader/{id}#x"),
        ] {
            assert_eq!(store_item(&url), Some(StoreItem { origin: Origin::ChromeStore, id: id.into() }), "{url}");
        }
        let edge = format!("https://microsoftedge.microsoft.com/addons/detail/dark-reader/{id}?hl=en");
        assert_eq!(store_item(&edge).unwrap().origin, Origin::EdgeStore);
        for url in [
            format!("http://chromewebstore.google.com/detail/x/{id}"),
            format!("https://chromewebstore.google.com.evil.test/detail/x/{id}"),
            format!("https://evil.test/chromewebstore.google.com/detail/x/{id}"),
            "https://chromewebstore.google.com/category/extensions".to_string(),
            format!("https://chromewebstore.google.com/detail/a/b/{id}"),
        ] {
            assert_eq!(store_item(&url), None, "{url}");
        }
        assert_eq!(parse_link(&format!("  {id}\n")).unwrap().id, id);
        assert_eq!(parse_link(&format!("chromewebstore.google.com/detail/x/{id}")).unwrap().id, id);
        assert_eq!(parse_link("dark reader"), None);
    }

    #[test]
    fn a_download_of_the_engine_for_a_store_is_recognised() {
        let url = |id: &str| {
            format!(
                "https://permanently-removed.invalid/?response=redirect&os=win&acceptformat=crx3,puff&x=id%3D{id}%26installsource%3Dondemand%26uc"
            )
        };
        assert_eq!(engine_request(&url(A)), Some(A));
        for other in [
            url("short"),
            url("%C3%A9"),
            format!("https://a.test/x.crx?x=id%3D{A}"),
            "https://a.test/a.zip".into(),
            "x".into(),
        ] {
            assert_eq!(engine_request(&other), None, "{other}");
        }
    }

    #[test]
    fn a_website_can_not_speak_for_an_extension() {
        let mut store = ExtensionStore::default();
        store.put(Prepared { compat_file: Some("c.js".into()), mark: "m4rk".into(), ..new(A, "1", Origin::File, "a") });
        store.put(new(B, "1", Origin::Folder, "b"));
        let tab = |url: &str, place| Some(WantedTab { url: url.into(), place });
        let ask = |id: &str, asked: &str| {
            store.tab_to_open(&format!("{SCHEME}{id}/{GATE}#{asked}"), "https://a.test/", false)
        };
        let page = format!("{SCHEME}{A}/options.html?a=1#b");
        let encoded = page.replace(':', "%3A").replace('/', "%2F").replace('?', "%3F").replace('#', "%23");
        assert_eq!(ask(A, &format!("m4rk,1,{encoded}")), tab(&page, TabPlace::Front));
        assert_eq!(ask(A, &format!("m4rk,2,{encoded}")), tab(&page, TabPlace::OpenOne));
        assert_eq!(
            ask(A, "m4rk,0,https%3A%2F%2Fb.test%2F%3Fq%3D%C3%A9%2C1"),
            tab("https://b.test/?q=é,1", TabPlace::Behind)
        );
        for bad in [
            "guess,1,https%3A%2F%2Fb.test%2F",
            ",1,https%3A%2F%2Fb.test%2F",
            "m4rk,1,javascript%3Aalert(1)",
            "m4rk,1,file%3A%2F%2F%2Fc%3A%2Fx",
            "m4rk,1,gunwale%3A%2F%2Fsettings",
            &format!("m4rk,1,{}", protocol::to_load_url("gunwale://settings")),
            &format!("m4rk,1,{}", protocol::to_load_url("gunwale://passwords").to_uppercase()),
            &format!("m4rk,1,{SCHEME}{B}/x.html"),
            "m4rk",
            "",
        ] {
            assert_eq!(ask(A, bad), None, "{bad}");
        }
        assert_eq!(ask(B, ",1,https%3A%2F%2Fb.test%2F"), None, "one without a mark can't be spoken for");
        // The engine still runs the version from before.
        let mut updated = store.clone();
        updated.get_mut(A).unwrap().in_engine = true;
        updated.put(Prepared { mark: "n3w".into(), ..new(A, "2", Origin::File, "a2") });
        for (mark, opens) in [("m4rk", true), ("n3w", true), ("old", false)] {
            let url = format!("{SCHEME}{A}/{GATE}#{mark},1,https%3A%2F%2Fb.test%2F");
            assert_eq!(updated.tab_to_open(&url, "https://a.test/", false).is_some(), opens, "{mark}");
        }
        store.get_mut(A).unwrap().enabled = false;
        assert_eq!(store.tab_to_open(&page, &page, true), None, "it is off");
    }

    #[test]
    fn a_website_can_not_hand_data_to_a_page_of_an_extension() {
        let mut store = store_with(A, true);
        store.get_mut(A).unwrap().compat_file = Some("c.js".into());
        let page_to_open = |url: &str, source: &str| store.tab_to_open(url, source, true).map(|tab| tab.url);
        let page = format!("{SCHEME}{A}/welcome.html?token=1#x");
        assert_eq!(page_to_open(&page, &format!("{SCHEME}{A}/popup.html")).as_deref(), Some(page.as_str()));
        let plain = format!("{SCHEME}{A}/welcome.html");
        for source in
            ["https://a.test/", "", &format!("{SCHEME}{B}/popup.html"), &format!("https://a.test/{SCHEME}{A}/")]
        {
            assert_eq!(page_to_open(&page, source).as_deref(), Some(plain.as_str()), "{source}");
            assert_eq!(store.tab_to_open(&page, source, false), None, "nobody clicked");
        }
        for url in ["https://a.test/", "chrome-extension://short/x.html", "chrome-extension://", "javascript:alert(1)"]
        {
            assert_eq!(page_to_open(url, url), None, "{url}");
        }
    }

    #[test]
    fn the_popup_script_carries_the_address_as_text() {
        let target = PopupTarget {
            tab: Some(("https://a.test/\"</script>\n".into(), 2)),
            site: site_pattern("https://a.test:8080/x"),
        };
        let script = popup_script(&target, Some("options.html"));
        assert!(script.contains(r#""address":"https://a.test/\"</script>\n""#), "{script}");
        assert!(script.contains(r#""order":2"#) && script.contains(r#""site":"https://a.test/*""#));
        assert!(popup_script(&PopupTarget::default(), None).contains(r#""order":-1"#));
        assert_eq!(site_pattern("chrome-extension://x/"), None);
        assert!(background_script("ab").ends_with("(null, \"ab\");\n"));
    }

    #[test]
    fn only_folders_that_nobody_uses_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (used, old) = (dir.path().join("used"), dir.path().join("old"));
        for d in [&used, &old] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("a"), "x").unwrap();
        }
        std::fs::write(dir.path().join("file"), "x").unwrap();
        assert_eq!(leftovers(dir.path(), &[used].into()), [old]);
        assert!(leftovers(&dir.path().join("none"), &HashSet::new()).is_empty());
    }
}
