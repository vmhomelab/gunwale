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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aes_gcm::aead::OsRng;
use aes_gcm::aead::rand_core::RngCore;
use serde::{Deserialize, Serialize};

use crate::protocol;

pub mod crx;
pub mod install;
pub mod manifest;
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
    /// The version that the engine has, once it said so.
    pub loaded: Option<String>,
    /// The engine was asked to take it, in this version or an older one, and has to be told when it goes.
    pub in_engine: bool,
}

impl Extension {
    /// Whether the engine may have it. The list of an older version only knows what it took.
    pub fn is_in_engine(&self) -> bool {
        self.in_engine || self.loaded.is_some()
    }

    /// Its folder, when it is ours to delete and not the one of a developer.
    pub fn own_folder(&self) -> Option<&Path> {
        (self.origin != Origin::Folder).then_some(&self.dir)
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
    /// Removed here, but the engine still has them in its profile.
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
        let mut seen = std::collections::HashSet::new();
        self.extensions.retain(|e| crx::is_id(&e.id) && seen.insert(e.id.clone()));
        self.extensions.truncate(MAX_EXTENSIONS);
        self.removed.retain(|id| crx::is_id(id) && !seen.contains(id));
        self.removed.truncate(MAX_EXTENSIONS);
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

    /// Put a new version in the list. A known extension keeps its place and whether it is on. Returns
    /// what was there before.
    pub fn put(&mut self, new: install::Prepared) -> Option<Extension> {
        let install::Prepared { id, origin, dir, details, compat_file, mark } = new;
        self.removed.retain(|r| *r != id);
        let Details { name, description, version, options, icon, grants, rights, button, per_site, notes: _ } = details;
        let mut new = Extension {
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
            in_engine: false,
        };
        match self.extensions.iter_mut().find(|e| e.id == new.id) {
            Some(old) => {
                (new.enabled, new.pinned) = (old.enabled, old.pinned);
                new.in_engine = old.is_in_engine();
                Some(std::mem::replace(old, new))
            }
            None => {
                self.extensions.push(new);
                None
            }
        }
    }

    /// Take an extension out. Returns its folder if it is ours to delete.
    pub fn remove(&mut self, id: &str) -> Option<PathBuf> {
        let at = self.extensions.iter().position(|e| e.id == id)?;
        let gone = self.extensions.remove(at);
        if gone.is_in_engine() {
            self.removed.push(gone.id);
        }
        (gone.origin != Origin::Folder).then_some(gone.dir)
    }

    /// Give the extensions the background script of this version of the browser. The engine reads the
    /// ones that change again. Returns whether the list changed.
    pub fn renew_compat(&mut self) -> bool {
        let mut changed = false;
        for e in self.extensions.iter_mut().filter(|e| e.compat_version != COMPAT_VERSION) {
            if e.rights.is_empty() {
                // An older version kept only what it had shown.
                e.rights = manifest::load(&e.dir).map(|manifest| manifest::rights(&manifest)).unwrap_or_default();
            }
            if let Some(path) = e.compat_file.as_deref().and_then(zip::safe_path) {
                if e.mark.is_empty() {
                    e.mark = new_mark();
                }
                if let Err(e) = std::fs::write(e.dir.join(path), background_script(&e.mark)) {
                    tracing::warn!("an extension keeps its older script: {e}");
                    continue;
                }
                e.loaded = None;
            }
            e.compat_version = COMPAT_VERSION;
            changed = true;
        }
        changed
    }

    /// Whether the engine has to be told something. It keeps what it has between two starts, so
    /// this is mostly false, and then no web view is needed for it.
    pub fn is_out_of_date(&self) -> bool {
        !self.removed.is_empty() || self.extensions.iter().any(|e| e.enabled && e.loaded.as_ref() != Some(&e.version))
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
                Some(true) if !e.enabled => steps.push(EngineStep::Enable { id, on: false }),
                _ if e.enabled && e.loaded.as_ref() != Some(&e.version) => {
                    steps.push(EngineStep::Add { id, dir: e.dir.clone() })
                }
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
            if e.mark.is_empty() || mark != e.mark {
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
pub const COMPAT_VERSION: u32 = 3;

/// The folders in `root` that no extension of the list uses: old versions, and what an installation
/// left behind that did not come to its end.
pub fn leftovers(root: &Path, used: &[PathBuf]) -> Vec<PathBuf> {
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
        Prepared { id: id.into(), origin, dir: dir.into(), details, compat_file: None, mark: String::new() }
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

        assert_eq!(store.remove(A), Some(PathBuf::from("one")));
        assert!(store.is_out_of_date() && store.wants_engine() && !store.has_enabled(), "the engine has to forget it");
        assert_eq!(store.plan(&[(A.into(), true), (C.into(), true)]), [EngineStep::Remove { id: A.into() }]);
        assert_eq!(store.plan(&[]), []);
    }

    #[test]
    fn an_update_keeps_the_choice_and_returns_the_old_folder() {
        let mut store = store_with(A, true);
        store.put(new(B, "5", Origin::File, "b"));
        let a = store.get_mut(A).unwrap();
        (a.enabled, a.pinned) = (false, true);
        assert_eq!(store.put(new(A, "2.0", Origin::ChromeStore, "two")).unwrap().dir, PathBuf::from("one"));
        let a = store.get(A).unwrap();
        assert!(a.pinned);
        assert_eq!((a.version.as_str(), a.enabled, a.loaded.as_ref()), ("2.0", false, None));
        assert_eq!(store.extensions[0].id, A);
        // The folder of a developer is never ours to delete.
        store.put(new(C, "1", Origin::Folder, "work"));
        assert_eq!(store.put(new(C, "2", Origin::Folder, "work")).unwrap().own_folder(), None);
        assert_eq!(store.remove(C), None);
        assert!(store.removed.is_empty(), "the engine never had it");
        store.remove(A);
        assert_eq!(store.removed, [A]);
        store.put(new(A, "3.0", Origin::ChromeStore, "three"));
        assert!(store.removed.is_empty(), "it is back");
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
        let loaded: Vec<bool> = store.extensions.iter().map(|e| e.loaded.is_some()).collect();
        assert_eq!(loaded, [false, true, true]);
    }

    #[test]
    fn a_changed_file_can_not_bring_in_other_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(EXTENSIONS_FILE);
        let text =
            format!(r#"{{"extensions":[{{"id":"{A}"}},{{"id":"../x"}},{{"id":"{A}"}}],"removed":["{A}","{B}","no"]}}"#);
        std::fs::write(&file, text).unwrap();
        let store = ExtensionStore::load_lazy(&file);
        assert_eq!((store.extensions.len(), store.removed.as_slice()), (1, &[B.to_string()][..]));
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
        assert_eq!(leftovers(dir.path(), std::slice::from_ref(&used)), [old]);
        assert!(leftovers(&dir.path().join("none"), &[]).is_empty());
    }
}
