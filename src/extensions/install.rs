//! From an address or a file to an unpacked extension that is ready to be added.
//!
//! Everything here runs on a thread of its own ([`spawn`]) and nothing is installed yet when it
//! ends: the person first sees what the extension may do. Until then its files wait in a folder of
//! their own, which [`Prepared::discard`] removes again.
//!
//! A package from a store has to pass three checks: the SHA-256 that the store gives over HTTPS (the
//! files of Edge Add-ons themselves come over plain HTTP), the id that was asked for, and the
//! signature of the developer, whose key makes that id.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use super::crx::{self, Package};
use super::manifest::{self, Details, ManifestError};
use super::zip::{Archive, ZipError};
use super::{Origin, StoreItem};
use crate::{outside, owner_only};

/// Largest package. The biggest ones in the stores have some 100 MB.
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;
const MAX_ANSWER: u64 = 1024 * 1024;
const MAX_REDIRECTS: usize = 4;
/// Chrome's own file with checksums of the package. An unpacked extension may not have it.
const STORE_METADATA: &str = "_metadata";

/// Why an extension could not be prepared. Each one has a text in `extensions.error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Offline,
    /// The store has no such extension, or not for this engine.
    NotFound,
    NotAnExtension,
    /// Not the file that the store or the developer made.
    Damaged,
    TooLarge,
    Disk(String),
    /// The system gives no thread for it.
    Busy,
}

impl InstallError {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::NotFound => "notFound",
            Self::NotAnExtension => "notAnExtension",
            Self::Damaged => "damaged",
            Self::TooLarge => "tooLarge",
            Self::Disk(_) => "disk",
            Self::Busy => "busy",
        }
    }
}

impl From<io::Error> for InstallError {
    fn from(e: io::Error) -> Self {
        Self::Disk(e.to_string())
    }
}

impl From<ZipError> for InstallError {
    fn from(e: ZipError) -> Self {
        match e {
            ZipError::Damaged => Self::Damaged,
            ZipError::TooLarge => Self::TooLarge,
        }
    }
}

impl From<ManifestError> for InstallError {
    fn from(e: ManifestError) -> Self {
        match e {
            ManifestError::Unreadable => Self::Damaged,
            ManifestError::NotAnExtension => Self::NotAnExtension,
        }
    }
}

/// What to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Store(StoreItem),
    /// A `.crx` or `.zip` file.
    File(PathBuf),
    /// The folder with a `manifest.json`.
    Folder(PathBuf),
}

/// An extension whose files are ready. It is not in the list yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub id: String,
    pub origin: Origin,
    pub dir: PathBuf,
    pub details: Details,
    /// Where our script for its background is, inside of `dir`.
    pub compat_file: Option<String>,
    /// See [`super::Extension::mark`].
    pub mark: String,
    /// The owner of the key that makes the id signed it. Without that anybody can use the id or the name of
    /// another extension.
    pub is_signed: bool,
}

impl Prepared {
    /// It will not be installed after all: delete the files, off the UI thread.
    pub fn discard(self) {
        if self.origin != Origin::Folder {
            remove_folder(self.dir);
        }
    }
}

/// Delete a folder of an extension without waiting for it.
pub fn remove_folder(dir: PathBuf) {
    let spawned = std::thread::Builder::new().name("extension-files".into()).spawn(move || {
        if let Err(e) = fs::remove_dir_all(&dir) {
            tracing::debug!("{} stays until the next start: {e}", dir.display());
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("could not start a thread: {e}");
    }
}

/// Prepare `source` on a thread of its own. `root` is the folder of all extensions. After an error
/// `done` never hears anything.
pub fn spawn(
    source: Source,
    root: PathBuf,
    language: String,
    done: impl FnOnce(Result<Prepared, InstallError>) + Send + 'static,
) -> Result<(), InstallError> {
    let spawned = std::thread::Builder::new().name("extension-install".into()).spawn(move || {
        let result = prepare(&source, &root, &language);
        if let Err(e) = &result {
            tracing::warn!("could not prepare the extension: {e:?}");
        }
        done(result);
    });
    spawned.map(drop).map_err(no_thread)
}

fn no_thread(e: io::Error) -> InstallError {
    tracing::error!("could not start a thread: {e}");
    InstallError::Busy
}

fn prepare(source: &Source, root: &Path, language: &str) -> Result<Prepared, InstallError> {
    match source {
        Source::Folder(dir) => {
            let manifest = manifest::load(dir)?;
            // Without a key in the manifest the engine makes the id from the path.
            let id = key_in(&manifest).map_or_else(|| id_of_folder(dir), |key| crx::id_of_key(&key));
            let details = manifest::details(dir, &manifest, language);
            // The files of a developer are theirs: nothing is written there.
            let (dir, mark) = (dir.clone(), String::new());
            Ok(Prepared { id, origin: Origin::Folder, dir, details, compat_file: None, mark, is_signed: false })
        }
        Source::File(path) => {
            if fs::metadata(path)?.len() > MAX_PACKAGE {
                return Err(InstallError::TooLarge);
            }
            unpack(&fs::read(path)?, None, Origin::File, root, language)
        }
        Source::Store(item) => {
            let agent = agent();
            let update = ask_store(&agent, item.origin, &[(item.id.clone(), "0".to_string())])?
                .into_iter()
                .find(|u| u.id == item.id)
                .ok_or(InstallError::NotFound)?;
            let bytes = download(&agent, item.origin, &update)?;
            unpack(&bytes, Some(&item.id), item.origin, root, language)
        }
    }
}

// ----------------------------------------------------------------------
// Files
// ----------------------------------------------------------------------

/// Unpack a package or a plain archive into a new folder under `root`.
fn unpack(
    bytes: &[u8],
    wanted: Option<&str>,
    origin: Origin,
    root: &Path,
    language: &str,
) -> Result<Prepared, InstallError> {
    let package = if crx::is_package(bytes) {
        let package = Package::open(bytes).ok_or(InstallError::Damaged)?;
        if !crate::platform::verify_rsa_sha256(package.key, &package.digest(), package.signature) {
            return Err(InstallError::Damaged);
        }
        Some(package)
    } else {
        None
    };
    // What a store sends is always signed, and is the extension that was asked for.
    if let Some(wanted) = wanted
        && package.as_ref().is_none_or(|p| p.id != wanted)
    {
        return Err(InstallError::Damaged);
    }
    let archive = Archive::open(package.as_ref().map_or(bytes, |p| p.archive))?;
    let (dir, mark) = (new_folder(root)?, super::new_mark());
    let key = package.as_ref().map(|p| p.key);
    let written = write_files(&archive, &dir).and_then(|()| finish(&dir, key, &mark));
    let result = written.map(|(id, manifest, compat_file)| {
        let details = manifest::details(&dir, &manifest, language);
        // Nothing gets here with a signature that is wrong.
        Prepared { id, origin, dir: dir.clone(), details, compat_file, mark, is_signed: package.is_some() }
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

fn new_folder(root: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let time = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis());
    let dir = root.join(format!("{time:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed)));
    owner_only::create_dir(&dir)?;
    Ok(dir)
}

fn write_files(archive: &Archive, dir: &Path) -> Result<(), InstallError> {
    // Some archives hold one folder with everything in it.
    let is_manifest = |p: &&PathBuf| p.file_name().is_some_and(|n| n == "manifest.json");
    let top = archive.paths().filter(is_manifest).min_by_key(|p| p.components().count());
    let top = top.and_then(|p| p.parent()).ok_or(InstallError::NotAnExtension)?;
    for (at, path) in archive.paths().enumerate() {
        let Ok(path) = path.strip_prefix(top) else { continue };
        if path.starts_with(STORE_METADATA) {
            continue;
        }
        let target = dir.join(path);
        if let Some(parent) = target.parent() {
            owner_only::create_dir(parent)?;
        }
        owner_only::create_file(&target)?.write_all(&archive.read(at)?)?;
    }
    Ok(())
}

/// Read the manifest and write the key in it: with the key the engine gives the extension the same id
/// as in the store. Extensions talk to their websites and accounts under that id.
fn finish(dir: &Path, key: Option<&[u8]>, mark: &str) -> Result<(String, Value, Option<String>), InstallError> {
    use base64::Engine;
    let mut manifest = manifest::load(dir)?;
    let key = key.map(<[u8]>::to_vec).or_else(|| key_in(&manifest)).unwrap_or_else(|| {
        // Nobody signed it. The engine only makes the id from this, which so stays the same for the
        // next version of the file, with everything that the extension saved.
        let name = manifest::details(dir, &manifest, "en").name;
        Sha256::new().chain_update(b"unsigned extension\0").chain_update(name).finalize().to_vec()
    });
    manifest["key"] = Value::String(base64::engine::general_purpose::STANDARD.encode(&key));
    let id = crx::id_of_key(&key);
    if manifest::is_per_site(&manifest) {
        let field =
            if manifest["manifest_version"] == 2 { "optional_permissions" } else { "optional_host_permissions" };
        let mut sites: Vec<Value> = manifest[field].as_array().cloned().unwrap_or_default();
        // Optional: the engine asks the person each time, with the name of the site. All of them,
        // because it lets nobody take a picture of a page with less.
        sites.push(Value::from("<all_urls>"));
        manifest[field] = Value::Array(sites);
    }
    let compat_file = add_compat(dir, &mut manifest, mark)?;
    let text = serde_json::to_vec(&manifest).map_err(io::Error::other)?;
    owner_only::create_file(&dir.join("manifest.json"))?.write_all(&text)?;
    Ok((id, manifest, compat_file))
}

/// A name for a file of ours in the folder of an extension that has none of this name.
fn free_name(folder: &Path, name: &str) -> String {
    let numbered = |n: u32| if n == 1 { format!("{name}.js") } else { format!("{name}-{n}.js") };
    // An archive has at most some thousands of files.
    (1..).map(numbered).find(|name| !folder.join(name).exists()).unwrap_or_default()
}

/// Put our script (`compat.js`) before the background of the extension. Returns where it is.
fn add_compat(dir: &Path, manifest: &mut Value, mark: &str) -> Result<Option<String>, InstallError> {
    // `get_mut`, never an index: that would write `null` where there is nothing, which the engine
    // refuses.
    let Some(background) = manifest.get_mut("background").filter(|b| b.is_object()) else { return Ok(None) };
    let write = |path: &str, text: &str| -> Result<(), InstallError> {
        let path = super::zip::safe_path(path).ok_or(InstallError::Damaged)?;
        Ok(owner_only::create_file(&dir.join(path))?.write_all(text.as_bytes())?)
    };
    let own_file = |value: &Value| {
        let path = value.as_str()?.trim_start_matches("./").trim_start_matches('/').to_string();
        super::zip::safe_path(&path).filter(|p| dir.join(p).is_file()).map(|_| path)
    };
    if let Some(worker) = own_file(&background["service_worker"]) {
        // In the folder of the worker, because its own imports are relative to it.
        let (folder, name) = worker.rsplit_once('/').map_or(("", worker.as_str()), |(f, n)| (f, n));
        let place = |file: &str| if folder.is_empty() { file.to_string() } else { format!("{folder}/{file}") };
        // `browser-compat.js`, and the worker that starts it before the one of the extension.
        let folder = dir.join(folder);
        let (script, start) = (free_name(&folder, "browser-compat"), free_name(&folder, "browser-compat-worker"));
        let text = if background["type"] == "module" {
            let name = Value::from(format!("./{name}"));
            format!("import \"./{script}\";\nimport {name};\n")
        } else {
            format!("importScripts(\"{script}\", {});\n", Value::from(name))
        };
        write(&place(&script), &super::background_script(mark))?;
        write(&place(&start), &text)?;
        background["service_worker"] = Value::from(place(&start));
        return Ok(Some(place(&script)));
    }
    let script = free_name(dir, "browser-compat");
    if let Some(scripts) = background.get_mut("scripts").and_then(Value::as_array_mut) {
        scripts.insert(0, Value::from(script.as_str()));
    } else if let Some(page) = own_file(&background["page"]) {
        let text = String::from_utf8_lossy(&fs::read(dir.join(&page))?).into_owned();
        // Letters outside of ASCII keep their place in this one.
        let at = text.to_ascii_lowercase().find("<script").unwrap_or(text.len());
        let (before, after) = text.split_at(at);
        write(&page, &format!("{before}<script src=\"/{script}\"></script>{after}"))?;
    } else {
        return Ok(None);
    }
    write(&script, &super::background_script(mark))?;
    Ok(Some(script))
}

fn key_in(manifest: &Value) -> Option<Vec<u8>> {
    use base64::Engine;
    let text: String = manifest["key"].as_str()?.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD.decode(text).ok().filter(|key| !key.is_empty())
}

/// The id that Chromium gives to a folder: made from the bytes of its path, which has two bytes a
/// letter on Windows, where the drive is a capital.
fn id_of_folder(dir: &Path) -> String {
    #[cfg(windows)]
    let bytes: Vec<u8> = {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        if let [drive, colon, ..] = wide.as_mut_slice()
            && *colon == u16::from(b':')
            && let Ok(letter) = u8::try_from(*drive)
        {
            *drive = u16::from(letter.to_ascii_uppercase());
        }
        wide.into_iter().flat_map(u16::to_le_bytes).collect()
    };
    #[cfg(not(windows))]
    let bytes = dir.as_os_str().as_encoded_bytes().to_vec();
    crx::id_of_key(&bytes)
}

// ----------------------------------------------------------------------
// Stores
// ----------------------------------------------------------------------

/// A version that a store offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreVersion {
    pub id: String,
    pub version: String,
    url: String,
    sha256: String,
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        // For each read: a large package on a slow line takes as long as it takes.
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build();
    outside::Guard::default().agent(config)
}

/// Redirects are followed here, one by one: none leads into the local network or away from HTTPS.
fn get(agent: &ureq::Agent, url: &str) -> Result<ureq::http::Response<ureq::Body>, InstallError> {
    let mut url = Url::parse(url).map_err(|_| InstallError::NotFound)?;
    for _ in 0..=MAX_REDIRECTS {
        let response = agent.get(url.as_str()).call().map_err(|e| {
            tracing::debug!("the store does not answer: {e}");
            InstallError::Offline
        })?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let to = response.headers().get("location").and_then(|to| outside::redirect(&url, to.to_str().ok()?));
        url = to.ok_or(InstallError::Offline)?;
    }
    Err(InstallError::Offline)
}

/// The address that tells about new versions of `known` (id, version). It says which extensions the
/// person has and nothing else: no name, no number of this copy.
fn update_address(origin: Origin, engine: &str, known: &[(String, String)]) -> Option<String> {
    let service = match origin {
        Origin::ChromeStore => "https://clients2.google.com/service/update2/crx?response=updatecheck",
        Origin::EdgeStore => {
            "https://edge.microsoft.com/extensionwebstorebase/v1/crx?response=updatecheck&prod=chromiumcrx"
        }
        Origin::File | Origin::Folder => return None,
    };
    let mut url = format!("{service}&acceptformat=crx3&prodversion={engine}");
    for (id, version) in known {
        let version: String = version.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
        url.push_str(&format!("&x=id%3D{id}%26v%3D{version}%26uc"));
    }
    Some(url)
}

/// The version of the engine, as the stores want it: they only offer what it can run.
fn engine_version() -> String {
    let version = wry::webview_version().unwrap_or_default();
    let version = version.split_whitespace().next().unwrap_or_default();
    let is_version = version.split('.').count() == 4 && version.chars().all(|c| c.is_ascii_digit() || c == '.');
    if is_version { version.to_string() } else { "140.0.0.0".to_string() }
}

fn read_answer(response: ureq::http::Response<ureq::Body>, limit: u64) -> Result<Vec<u8>, InstallError> {
    if response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .is_some_and(|n: u64| n > limit)
    {
        return Err(InstallError::TooLarge);
    }
    let mut bytes = Vec::new();
    response.into_body().into_reader().take(limit + 1).read_to_end(&mut bytes).map_err(|_| InstallError::Offline)?;
    if bytes.len() as u64 > limit { Err(InstallError::TooLarge) } else { Ok(bytes) }
}

fn ask_store(
    agent: &ureq::Agent,
    origin: Origin,
    known: &[(String, String)],
) -> Result<Vec<StoreVersion>, InstallError> {
    let url = update_address(origin, &engine_version(), known).ok_or(InstallError::NotFound)?;
    let response = get(agent, &url)?;
    match response.status().as_u16() {
        200 => Ok(read_versions(&String::from_utf8_lossy(&read_answer(response, MAX_ANSWER)?))),
        404 | 204 => Err(InstallError::NotFound),
        _ => Err(InstallError::Offline),
    }
}

fn download(agent: &ureq::Agent, origin: Origin, version: &StoreVersion) -> Result<Vec<u8>, InstallError> {
    // Microsoft hands out its files without encryption. The checksum came with it.
    let allowed =
        version.url.starts_with("https://") || (origin == Origin::EdgeStore && version.url.starts_with("http://"));
    if !allowed || version.sha256.len() != 64 {
        return Err(InstallError::NotFound);
    }
    let response = get(agent, &version.url)?;
    if response.status().as_u16() != 200 {
        return Err(InstallError::Offline);
    }
    let bytes = read_answer(response, MAX_PACKAGE)?;
    let sum: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if sum.eq_ignore_ascii_case(&version.sha256) { Ok(bytes) } else { Err(InstallError::Damaged) }
}

/// The value of an attribute in one XML tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let value = tag.get(start..)?.split('"').next()?;
    let mut out = value.to_string();
    for (code, letter) in [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'"), ("&amp;", "&")] {
        out = out.replace(code, letter);
    }
    Some(out)
}

/// The versions in the answer of a store: `<app appid="…"><updatecheck status="ok" codebase="…" …/>`.
pub fn read_versions(xml: &str) -> Vec<StoreVersion> {
    let of_app = |app: &str| {
        let id = attribute(app.split('>').next()?, "appid").filter(|id| crx::is_id(id))?;
        let check = app.split_once("<updatecheck")?.1.split('>').next()?;
        Some(StoreVersion {
            id,
            version: attribute(check, "version")?,
            url: attribute(check, "codebase")?,
            sha256: attribute(check, "hash_sha256")?,
        })
    };
    xml.split("<app").skip(1).filter_map(of_app).collect()
}

/// Look for newer versions of `known` (id, origin, version) and prepare each of them. `found` is
/// called for every one, and `done` at the end with whether all stores answered. After an error neither
/// is.
pub fn spawn_updates(
    known: Vec<(String, Origin, String)>,
    root: PathBuf,
    language: String,
    found: impl Fn(Prepared) + Send + 'static,
    done: impl FnOnce(bool) + Send + 'static,
) -> Result<(), InstallError> {
    let spawned = std::thread::Builder::new().name("extension-updates".into()).spawn(move || {
        let agent = agent();
        let mut answered = true;
        for origin in [Origin::ChromeStore, Origin::EdgeStore] {
            let of_store: Vec<(String, String)> = known
                .iter()
                .filter(|(_, o, _)| *o == origin)
                .map(|(id, _, version)| (id.clone(), version.clone()))
                .collect();
            // An address has a limit: ask for a few at a time.
            for some in of_store.chunks(20) {
                let offered = match ask_store(&agent, origin, some) {
                    Ok(offered) => offered,
                    Err(e) => {
                        answered &= e != InstallError::Offline;
                        continue;
                    }
                };
                for new in offered {
                    let is_new =
                        some.iter().any(|(id, version)| *id == new.id && manifest::is_newer(&new.version, version));
                    if !is_new {
                        continue;
                    }
                    match download(&agent, origin, &new)
                        .and_then(|bytes| unpack(&bytes, Some(&new.id), origin, &root, &language))
                    {
                        Ok(prepared) => found(prepared),
                        Err(e) => {
                            tracing::warn!("no update for {}: {e:?}", new.id);
                            answered &= e != InstallError::Offline;
                        }
                    }
                }
            }
        }
        done(answered);
    });
    spawned.map(drop).map_err(no_thread)
}

#[cfg(test)]
mod tests {
    use super::super::zip::tests::pack;
    use super::*;

    const MANIFEST: &[u8] =
        br#"{"manifest_version":3,"name":"Test","version":"1.2","host_permissions":["https://a.test/*"]}"#;

    fn install(bytes: &[u8], root: &Path) -> Result<Prepared, InstallError> {
        unpack(bytes, None, Origin::File, root, "en")
    }

    #[test]
    fn an_archive_becomes_a_folder_with_a_key() {
        let root = tempfile::tempdir().unwrap();
        let zip = pack(&[("manifest.json", MANIFEST), ("js/a.js", b"1"), ("_metadata/verified_contents.json", b"{}")]);
        let made = install(&zip, root.path()).unwrap();
        assert_eq!((made.details.name.as_str(), made.details.version.as_str()), ("Test", "1.2"));
        assert_eq!(made.details.grants, ["host:a.test"]);
        assert!(crx::is_id(&made.id) && made.dir.starts_with(root.path()));
        assert_eq!(fs::read(made.dir.join("js").join("a.js")).unwrap(), b"1");
        assert!(!made.dir.join(STORE_METADATA).exists(), "the engine refuses that folder");
        let written = manifest::load(&made.dir).unwrap();
        assert_eq!(crx::id_of_key(&key_in(&written).unwrap()), made.id);
        // The next version is the same extension, in a folder of its own.
        let next = String::from_utf8_lossy(MANIFEST).replace("1.2", "1.3");
        let again = install(&pack(&[("manifest.json", next.as_bytes())]), root.path()).unwrap();
        assert!(again.id == made.id && again.dir != made.dir);
    }

    #[test]
    fn our_script_comes_before_the_background() {
        let root = tempfile::tempdir().unwrap();
        let read = |made: &Prepared, file: &str| fs::read_to_string(made.dir.join(file)).unwrap();
        let install = |version: u8, background: &str, files: &[(&str, &[u8])]| {
            let manifest =
                format!(r#"{{"manifest_version":{version},"name":"a","version":"1","background":{background}}}"#);
            let mut all = vec![("manifest.json", manifest.as_bytes())];
            all.extend_from_slice(files);
            install(&pack(&all), root.path()).unwrap()
        };

        let plain = super::tests::install(&pack(&[("manifest.json", MANIFEST)]), root.path()).unwrap();
        let classic = install(3, r#"{"service_worker":"/js/w'\".js"}"#, &[]);
        assert_eq!(classic.compat_file, None, "no such file, and no such name");
        let classic = install(3, r#"{"service_worker":"/js/w.js"}"#, &[("js/w.js", b"1")]);
        assert_eq!(classic.compat_file.as_deref(), Some("js/browser-compat.js"));
        assert_eq!(
            manifest::load(&classic.dir).unwrap()["background"]["service_worker"],
            "js/browser-compat-worker.js"
        );
        assert_eq!(read(&classic, "js/browser-compat-worker.js"), "importScripts(\"browser-compat.js\", \"w.js\");\n");
        assert_eq!(read(&classic, "js/browser-compat.js"), crate::extensions::background_script(&classic.mark));
        assert!(classic.mark.len() == 32 && classic.mark != plain.mark);

        let module = install(3, r#"{"service_worker":"w.js","type":"module"}"#, &[("w.js", b"1")]);
        assert_eq!(read(&module, "browser-compat-worker.js"), "import \"./browser-compat.js\";\nimport \"./w.js\";\n");

        let scripts = install(2, r#"{"scripts":["a.js","b.js"]}"#, &[("a.js", b"1")]);
        assert_eq!(
            manifest::load(&scripts.dir).unwrap()["background"]["scripts"],
            serde_json::json!(["browser-compat.js", "a.js", "b.js"])
        );

        let page = install(2, r#"{"page":"bg.html"}"#, &[("bg.html", "<p>é</p><SCRIPT src=a.js></SCRIPT>".as_bytes())]);
        assert_eq!(
            read(&page, "bg.html"),
            "<p>é</p><script src=\"/browser-compat.js\"></script><SCRIPT src=a.js></SCRIPT>"
        );
        assert!(page.dir.join("browser-compat.js").exists());
        // An extension can have files of these names itself.
        let own = [("browser-compat.js", &b"1"[..]), ("browser-compat-2.js", b"2")];
        let same = install(3, r#"{"service_worker":"browser-compat.js"}"#, &own);
        assert_eq!(same.compat_file.as_deref(), Some("browser-compat-3.js"));
        assert_eq!(
            read(&same, "browser-compat.js") + &read(&same, "browser-compat-2.js"),
            "12",
            "they stay as they are"
        );
        let started = read(&same, "browser-compat-worker.js");
        assert_eq!(started, "importScripts(\"browser-compat-3.js\", \"browser-compat.js\");\n");
        let same = install(2, r#"{"scripts":["browser-compat.js"]}"#, &own[..1]);
        assert_eq!(
            manifest::load(&same.dir).unwrap()["background"]["scripts"],
            serde_json::json!(["browser-compat-2.js", "browser-compat.js"])
        );
        assert_eq!(install(3, "{}", &[]).compat_file, None);
        for made in [&classic, &module, &scripts, &page, &plain] {
            assert!(!read(made, "manifest.json").contains("null"), "the engine refuses that");
        }
    }

    #[test]
    fn active_tab_becomes_a_question_for_each_site() {
        let root = tempfile::tempdir().unwrap();
        for (version, field) in [(3, "optional_host_permissions"), (2, "optional_permissions")] {
            let text = format!(
                r#"{{"manifest_version":{version},"name":"a","version":"1","permissions":["activeTab"],"{field}":["https://a.test/*"]}}"#
            );
            let made = install(&pack(&[("manifest.json", text.as_bytes())]), root.path()).unwrap();
            let manifest = manifest::load(&made.dir).unwrap();
            assert_eq!(manifest[field], serde_json::json!(["https://a.test/*", "<all_urls>"]));
            // Nothing that it may do by itself.
            assert_eq!(manifest["permissions"], serde_json::json!(["activeTab"]));
            assert!(
                made.details.per_site && made.details.grants.is_empty() && manifest.get("host_permissions").is_none()
            );
        }
        let zip = pack(&[("manifest.json", MANIFEST)]);
        let made = install(&zip, root.path()).unwrap();
        assert!(manifest::load(&made.dir).unwrap().get("optional_host_permissions").is_none());
    }

    #[test]
    fn everything_may_be_inside_one_folder() {
        let root = tempfile::tempdir().unwrap();
        let zip = pack(&[
            ("name-1.2/lib/manifest.json", b"{}"),
            ("name-1.2/manifest.json", MANIFEST),
            ("name-1.2/a.js", b"1"),
            ("other/b.js", b"2"),
        ]);
        let made = install(&zip, root.path()).unwrap();
        assert!(made.dir.join("a.js").exists() && made.dir.join("lib").join("manifest.json").exists());
        assert!(!made.dir.join("b.js").exists());
    }

    #[test]
    fn nothing_stays_of_what_can_not_be_installed() {
        let root = tempfile::tempdir().unwrap();
        for (files, error) in [
            (vec![("readme.txt", &b"x"[..])], InstallError::NotAnExtension),
            (vec![("manifest.json", &b"{"[..])], InstallError::Damaged),
            (
                vec![("manifest.json", &br#"{"manifest_version":3,"name":"a","version":"1","theme":{}}"#[..])],
                InstallError::NotAnExtension,
            ),
        ] {
            assert_eq!(install(&pack(&files), root.path()), Err(error));
        }
        assert_eq!(install(b"not an archive", root.path()), Err(InstallError::Damaged));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_package_that_nobody_signed_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let zip = pack(&[("manifest.json", MANIFEST)]);
        let package = crate::extensions::crx::tests::package(b"no key", b"no signature", &zip);
        assert_eq!(install(&package, root.path()), Err(InstallError::Damaged));
        // A store never sends an archive without a signature.
        let id = crx::id_of_key(b"no key");
        assert_eq!(unpack(&zip, Some(&id), Origin::ChromeStore, root.path(), "en"), Err(InstallError::Damaged));
    }

    #[test]
    fn the_answers_of_both_stores_are_read() {
        let chrome = r#"<?xml version="1.0"?><gupdate><daystart elapsed_days="1"/><app appid="ddkjiahejlhfcafbddmgiahcphecmpfh" status="ok"><updatecheck _esbAllowlist="true" codebase="https://a.test/x.crx" hash_sha256="f3" size="9" status="ok" version="2026.1"/></app><app appid="odfafepnkmbhccpbejgmiehpchacaeak" status="ok"><updatecheck status="noupdate"/></app></gupdate>"#;
        let found = read_versions(chrome);
        assert_eq!(found.len(), 1, "one has nothing new");
        assert_eq!((found[0].version.as_str(), found[0].sha256.as_str()), ("2026.1", "f3"));
        let edge = r#"<app appid="odfafepnkmbhccpbejgmiehpchacaeak" status="ok"><updatecheck status="ok" codebase="http://b.test/f?P1=1&amp;P2=4" version="1.2" hash_sha256="DE" /></app>"#;
        assert_eq!(read_versions(edge)[0].url, "http://b.test/f?P1=1&P2=4");
        for broken in ["", "<app", "<app appid=\"x\"><updatecheck", "<app appid=\"ddkjiahejlhfcafbddmgiahcphecmpfh\">"]
        {
            assert_eq!(read_versions(broken), []);
        }
    }

    #[test]
    fn a_store_is_only_told_which_extensions_there_are() {
        let known = [("ddkjiahejlhfcafbddmgiahcphecmpfh".to_string(), "1.0&evil=1".to_string())];
        let url = update_address(Origin::ChromeStore, "159.0.1.2", &known).unwrap();
        assert!(
            url.ends_with("&prodversion=159.0.1.2&x=id%3Dddkjiahejlhfcafbddmgiahcphecmpfh%26v%3D1.01%26uc"),
            "{url}"
        );
        assert_eq!(update_address(Origin::File, "1", &known), None);
    }

    #[test]
    fn a_file_is_only_taken_from_where_it_may_come() {
        let version = |url: &str, sha256: &str| StoreVersion {
            id: String::new(),
            version: String::new(),
            url: url.into(),
            sha256: sha256.into(),
        };
        let sum = "0".repeat(64);
        for (origin, url, sha256) in [
            (Origin::ChromeStore, "http://a.test/x.crx", sum.as_str()),
            (Origin::EdgeStore, "file:///c:/x.crx", sum.as_str()),
            (Origin::EdgeStore, "http://a.test/x.crx", ""),
        ] {
            assert_eq!(download(&agent(), origin, &version(url, sha256)), Err(InstallError::NotFound), "{url}");
        }
    }

    #[test]
    fn a_store_can_not_lead_into_the_local_network() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let version = StoreVersion {
            id: String::new(),
            version: String::new(),
            url: format!("http://{}/x.crx", server.local_addr().unwrap()),
            sha256: "0".repeat(64),
        };
        assert_eq!(download(&agent(), Origin::EdgeStore, &version), Err(InstallError::Offline));
        server.set_nonblocking(true).unwrap();
        assert!(server.accept().is_err(), "nobody even connected");
    }

    /// The stores themselves: `cargo test real_store -- --ignored`.
    #[test]
    #[ignore = "needs the network"]
    fn real_store_packages_pass_every_check() {
        let root = tempfile::tempdir().unwrap();
        for (origin, id) in [
            (Origin::ChromeStore, "eimadpbcbfnmbkopoojfekhnkhdbieeh"),
            (Origin::EdgeStore, "odfafepnkmbhccpbejgmiehpchacaeak"),
        ] {
            let made = prepare(&Source::Store(StoreItem { origin, id: id.into() }), root.path(), "en").unwrap();
            assert_eq!(made.id, id);
            assert!(made.details.icon.is_some() && !made.details.grants.is_empty(), "{:?}", made.details);
        }
        let nobody = StoreItem { origin: Origin::ChromeStore, id: "a".repeat(32) };
        assert_eq!(prepare(&Source::Store(nobody), root.path(), "en"), Err(InstallError::NotFound));
    }
}
