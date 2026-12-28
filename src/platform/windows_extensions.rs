//! Windows: extensions in WebView2, and the check of who signed them.
//!
//! The engine keeps an extension in the profile that it was added to and loads it again at the next
//! start, from the same folder. All calls need a web view of that profile: see
//! `Views::site_profile`.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use tao::platform::windows::WindowExtWindows;
use tao::window::Window;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    BrowserExtensionEnableCompletedHandler, BrowserExtensionRemoveCompletedHandler, FocusChangedEventHandler,
    NewWindowRequestedEventHandler, ProfileAddBrowserExtensionCompletedHandler,
    ProfileGetBrowserExtensionsCompletedHandler, WindowCloseRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{HLOCAL, HWND, LPARAM, LocalFree};
use windows::Win32::Security::Cryptography::{
    BCRYPT_KEY_HANDLE, BCRYPT_PAD_PKCS1, BCRYPT_PKCS1_PADDING_INFO, BCRYPT_SHA256_ALGORITHM, BCryptDestroyKey,
    BCryptVerifySignature, CERT_PUBLIC_KEY_INFO, CRYPT_DECODE_ALLOC_FLAG, CRYPT_IMPORT_PUBLIC_KEY_FLAGS,
    CryptDecodeObjectEx, CryptImportPublicKeyInfoEx2, X509_ASN_ENCODING, X509_PUBLIC_KEY_INFO,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetWindow, GetWindowLongW, IsWindowVisible,
    WS_EX_DLGMODALFRAME,
};
use windows::core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, w};
use wry::{WebView, WebViewExtWindows};

use super::{ExtensionMenuItem, TabSignal};
use crate::extensions::manifest::plain;
use crate::extensions::{EngineStep, SCHEME};

/// The engine can run extensions.
pub const EXTENSIONS: bool = true;

/// Something to call once with the answer of the engine, also when the question itself fails.
struct Answer<T>(Rc<Cell<Option<Callback<T>>>>);

type Callback<T> = Box<dyn FnOnce(T)>;

impl<T> Clone for Answer<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T> Answer<T> {
    fn new(done: impl FnOnce(T) + 'static) -> Self {
        Self(Rc::new(Cell::new(Some(Box::new(done)))))
    }

    fn give(&self, value: T) {
        if let Some(done) = self.0.take() {
            done(value);
        }
    }
}

fn profile_of(view: &WebView) -> windows::core::Result<ICoreWebView2Profile7> {
    // SAFETY: a live COM object of the web view, on the thread that made it.
    unsafe { view.webview().cast::<ICoreWebView2_13>()?.Profile()?.cast() }
}

fn with_list(view: &WebView, done: impl FnOnce(windows::core::Result<ICoreWebView2BrowserExtensionList>) + 'static) {
    let answer = Answer::new(done);
    let later = answer.clone();
    let asked = profile_of(view).and_then(|profile| {
        let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |result, list| {
            later.give(result.and_then(|()| list.ok_or_else(windows::core::Error::empty)));
            Ok(())
        }));
        // SAFETY: live COM objects; the engine keeps the handler until it has answered.
        unsafe { profile.GetBrowserExtensions(&handler) }
    });
    if let Err(e) = asked {
        answer.give(Err(e));
    }
}

fn read_list(
    list: &ICoreWebView2BrowserExtensionList,
) -> windows::core::Result<Vec<(String, bool, ICoreWebView2BrowserExtension)>> {
    let mut count = 0;
    // SAFETY: a live COM object, and out pointers that live as long as the calls.
    unsafe {
        list.Count(&mut count)?;
        (0..count)
            .map(|i| {
                let extension = list.GetValueAtIndex(i)?;
                let (mut id, mut on) = (PWSTR::null(), BOOL::default());
                extension.Id(&mut id)?;
                extension.IsEnabled(&mut on)?;
                Ok((take_pwstr(id), on.as_bool(), extension))
            })
            .collect()
    }
}

/// The extensions that the profile of `view` has (id, on), or `None` when the engine can't tell.
pub fn list_extensions(view: &WebView, done: impl FnOnce(Option<Vec<(String, bool)>>) + 'static) {
    with_list(view, |list| {
        done(match list.and_then(|list| read_list(&list)) {
            Ok(all) => Some(all.into_iter().map(|(id, on, _)| (id, on)).collect()),
            Err(e) => {
                tracing::warn!("the engine does not list its extensions: {e}");
                None
            }
        });
    });
}

/// Do one step in the profile of `view`. `done` gets whether it worked.
pub fn change_extension(view: &WebView, step: EngineStep, done: impl FnOnce(bool) + 'static) {
    let answer = Answer::new(move |result: windows::core::Result<()>| {
        if let Err(e) = &result {
            tracing::warn!("the engine refused an extension: {e}");
        }
        done(result.is_ok());
    });
    let later = answer.clone();
    let asked = match step {
        EngineStep::Add { dir, .. } => profile_of(view).and_then(|profile| {
            let handler = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |result, _| {
                later.give(result);
                Ok(())
            }));
            // SAFETY: live COM objects; the engine copies the path.
            unsafe { profile.AddBrowserExtension(&HSTRING::from(dir.as_os_str()), &handler) }
        }),
        EngineStep::Enable { id, on } => {
            with_extension(view, id, later, move |extension, later| {
                let handler = BrowserExtensionEnableCompletedHandler::create(Box::new(move |result| {
                    later.give(result);
                    Ok(())
                }));
                // SAFETY: a live COM object.
                unsafe { extension.Enable(on, &handler) }
            });
            Ok(())
        }
        EngineStep::Remove { id } => {
            with_extension(view, id, later, |extension, later| {
                let handler = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |result| {
                    later.give(result);
                    Ok(())
                }));
                // SAFETY: a live COM object.
                unsafe { extension.Remove(&handler) }
            });
            Ok(())
        }
    };
    if let Err(e) = asked {
        answer.give(Err(e));
    }
}

/// Only the list of the engine leads to an extension that it already has.
fn with_extension(
    view: &WebView,
    id: String,
    answer: Answer<windows::core::Result<()>>,
    act: impl FnOnce(&ICoreWebView2BrowserExtension, Answer<windows::core::Result<()>>) -> windows::core::Result<()>
    + 'static,
) {
    with_list(view, move |list| {
        let done = list
            .and_then(|list| read_list(&list))
            .and_then(|all| all.into_iter().find(|(known, ..)| *known == id).ok_or_else(windows::core::Error::empty))
            .and_then(|(_, _, extension)| act(&extension, answer.clone()));
        if let Err(e) = done {
            answer.give(Err(e));
        }
    });
}

/// Watch the popup of an extension: `left` when it loses the keyboard, `closed` when its page calls
/// `window.close()`.
pub fn attach_extension_popup(view: &WebView, left: impl Fn() + 'static, closed: impl Fn() + 'static) {
    let mut token = Default::default();
    // SAFETY: live COM objects owned by the web view, on the thread that made it.
    let result = unsafe {
        view.controller()
            .add_LostFocus(
                &FocusChangedEventHandler::create(Box::new(move |_, _| {
                    left();
                    Ok(())
                })),
                &mut token,
            )
            .and_then(|()| {
                view.webview().add_WindowCloseRequested(
                    &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                        closed();
                        Ok(())
                    })),
                    &mut token,
                )
            })
    };
    if let Err(e) = result {
        tracing::warn!("the popup of an extension can't be watched: {e}");
    }
}

/// Whether the engine asks something in a window of its own over `window`, such as whether an
/// extension may have a permission.
pub fn is_asking(window: &Window) -> bool {
    struct Search {
        own: HWND,
        found: bool,
    }
    unsafe extern "system" fn look(other: HWND, search: LPARAM) -> BOOL {
        // SAFETY: `search` is the one below, which outlives the enumeration. The calls take any window.
        unsafe {
            let search = &mut *(search.0 as *mut Search);
            let is_dialog = GetWindowLongW(other, GWL_EXSTYLE) as u32 & WS_EX_DLGMODALFRAME.0 != 0;
            search.found = is_dialog
                && IsWindowVisible(other).as_bool()
                && GetWindow(other, GW_OWNER).is_ok_and(|owner| GetAncestor(owner, GA_ROOT) == search.own);
            BOOL::from(!search.found)
        }
    }
    let mut search = Search { own: HWND(window.hwnd() as _), found: false };
    // SAFETY: the callback only runs during this call. It ends with an error when `look` stops it.
    let _ = unsafe { EnumWindows(Some(look), LPARAM(&raw mut search as isize)) };
    search.found
}

/// Report when something asks for a new tab with a page of an extension. The handler of `wry`, which
/// runs before this one and refuses those addresses, does not know who asked.
pub(super) fn attach_extension_pages(
    webview: &ICoreWebView2,
    signal: Rc<dyn Fn(TabSignal)>,
) -> windows::core::Result<()> {
    let handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut raw = PWSTR::null();
        // SAFETY: a live COM object during its event, and out pointers that live as long as the calls.
        unsafe {
            args.Uri(&mut raw)?;
            let url = take_pwstr(raw);
            if url.starts_with(SCHEME) {
                let mut raw = PWSTR::null();
                let source = args
                    .cast::<ICoreWebView2NewWindowRequestedEventArgs3>()
                    .and_then(|args| args.OriginalSourceFrameInfo())
                    .and_then(|frame| frame.Source(&mut raw))
                    .map(|()| take_pwstr(raw))
                    .unwrap_or_default();
                let mut by_person = BOOL::default();
                args.IsUserInitiated(&mut by_person)?;
                signal(TabSignal::OpenExtensionPage { url, source, by_person: by_person.as_bool() });
            }
        }
        Ok(())
    }));
    let mut token = Default::default();
    // SAFETY: a live COM object, on the thread that made it.
    unsafe { webview.add_NewWindowRequested(&handler, &mut token) }
}

/// Entries of one menu that are read, and how deep they may be nested. Chromium allows 6 levels.
const MAX_MENU_ITEMS: u32 = 60;
const MAX_MENU_DEPTH: u8 = 6;

/// Read an entry that an extension added to the menu of a page. `None` for a line between them.
pub(super) fn menu_item(
    item: &ICoreWebView2ContextMenuItem,
    depth: u8,
) -> windows::core::Result<Option<ExtensionMenuItem>> {
    let mut raw = PWSTR::null();
    let (mut kind, mut enabled, mut checked, mut command) = Default::default();
    // SAFETY: a live COM object during its event, and out pointers that live as long as the calls.
    unsafe {
        item.Kind(&mut kind)?;
        if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR {
            return Ok(None);
        }
        item.Label(&mut raw)?;
        item.IsEnabled(&mut enabled)?;
        item.IsChecked(&mut checked)?;
        item.CommandId(&mut command)?;
    }
    let is_choice =
        kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_CHECK_BOX || kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_RADIO;
    let mut children = Vec::new();
    if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SUBMENU && depth < MAX_MENU_DEPTH {
        let mut count = 0;
        // SAFETY: as above.
        unsafe {
            let items = item.Children()?;
            items.Count(&mut count)?;
            for i in 0..count.min(MAX_MENU_ITEMS) {
                children.extend(menu_item(&items.GetValueAtIndex(i)?, depth + 1)?);
            }
        }
    }
    let label = plain(&take_pwstr(raw), 80);
    let checked = is_choice.then(|| checked.as_bool());
    Ok(Some(ExtensionMenuItem { label, command, enabled: enabled.as_bool(), checked, children }))
}

/// Ask for the file of an extension (`.crx` or `.zip`).
pub fn pick_extension_file(window: &Window, kind: &str) -> Option<PathBuf> {
    let name = HSTRING::from(kind);
    let types = [COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: w!("*.crx;*.zip") }];
    // SAFETY: COM is initialized on the main UI thread by tao/wry; every COM interface pointer is
    // RAII-managed, the texts live as long as the dialog, and `CoTaskMemFree` frees the path.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dialog.SetOptions(dialog.GetOptions().unwrap_or_default() | FOS_FORCEFILESYSTEM);
        let _ = dialog.SetFileTypes(&types);
        dialog.Show(Some(HWND(window.hwnd() as _))).ok()?;
        let raw = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = raw.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(raw.0.cast()));
        path
    }
}

/// Whether `signature` is the one that the owner of `key` (`SubjectPublicKeyInfo`, DER) made for a
/// SHA-256 `digest`: RSA with PKCS #1 v1.5 padding.
pub fn verify_rsa_sha256(key: &[u8], digest: &[u8; 32], signature: &[u8]) -> bool {
    let encoding = X509_ASN_ENCODING;
    let mut info: *mut CERT_PUBLIC_KEY_INFO = std::ptr::null_mut();
    let mut len = 0u32;
    let mut handle = BCRYPT_KEY_HANDLE::default();
    // SAFETY: Windows allocates `info` and it is freed below, after its last use. The other pointers
    // are to locals that live as long as the calls, and the slices carry their lengths.
    unsafe {
        let read = CryptDecodeObjectEx(
            encoding,
            X509_PUBLIC_KEY_INFO,
            key,
            CRYPT_DECODE_ALLOC_FLAG,
            None,
            Some((&raw mut info).cast()),
            &mut len,
        );
        if read.is_err() || info.is_null() {
            return false;
        }
        let imported = CryptImportPublicKeyInfoEx2(encoding, info, CRYPT_IMPORT_PUBLIC_KEY_FLAGS(0), None, &mut handle);
        LocalFree(Some(HLOCAL(info.cast())));
        if imported.is_err() {
            return false;
        }
        let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
        let status =
            BCryptVerifySignature(handle, Some((&raw const padding).cast()), digest, signature, BCRYPT_PAD_PKCS1);
        let _ = BCryptDestroyKey(handle);
        status.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// Made with OpenSSL: a 2048-bit key, and its signature of `MESSAGE`.
    const MESSAGE: &[u8] = b"CRX3 SignedData";
    const KEY: &str = include_str!("../../tests/data/rsa_key.b64");
    const SIGNATURE: &str = include_str!("../../tests/data/rsa_signature.b64");

    fn decode(text: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(text.split_whitespace().collect::<String>()).unwrap()
    }

    #[test]
    fn only_the_owner_of_the_key_can_sign() {
        let (key, signature) = (decode(KEY), decode(SIGNATURE));
        let digest: [u8; 32] = Sha256::digest(MESSAGE).into();
        assert!(verify_rsa_sha256(&key, &digest, &signature));
        let mut other = digest;
        other[0] ^= 1;
        assert!(!verify_rsa_sha256(&key, &other, &signature));
        let mut changed = signature.clone();
        changed[10] ^= 1;
        assert!(!verify_rsa_sha256(&key, &digest, &changed));
        assert!(!verify_rsa_sha256(&key, &digest, &[]));
        for broken in [&b""[..], b"no key", &key[..key.len() / 2]] {
            assert!(!verify_rsa_sha256(broken, &digest, &signature));
        }
    }
}
