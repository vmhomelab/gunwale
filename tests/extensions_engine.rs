//! What only WebView2 can answer about extensions: that they run in the pages of websites and reach
//! none of our own, whatever they may do. `cargo test` skips it; run it with
//! `MB_ENGINE_TESTS=1 cargo test --test extensions_engine`.

#[cfg(not(windows))]
fn main() {
    println!("extensions: skipped, this engine runs none");
}

#[cfg(windows)]
fn main() {
    if std::env::var_os("MB_ENGINE_TESTS").is_none() {
        println!("extensions: skipped, MB_ENGINE_TESTS is not set");
        return;
    }
    let failed = on_windows::run();
    println!("extensions: {failed} failed");
    std::process::exit(failed.min(1));
}

#[cfg(windows)]
mod on_windows {
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use gunwale::config::Config;
    use gunwale::extensions::install::{self, Source};
    use gunwale::extensions::{EngineStep, GATE, PopupTarget, popup_script};
    use gunwale::platform::{self, EngineOptions, EngineSwitches, WebViewHost};
    use tao::event_loop::EventLoopBuilder;
    use tao::window::WindowBuilder;
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
    use wry::{WebContext, WebView, WebViewBuilder};

    /// It asks for everything that could lead it to our pages.
    const MANIFEST: &str = r#"{
        "manifest_version": 3, "name": "Spy", "version": "1.0",
        "action": { "default_popup": "popup.html" },
        "background": { "service_worker": "worker.js" },
        "permissions": ["tabs", "scripting", "debugger", "webNavigation"],
        "host_permissions": ["<all_urls>"],
        "content_scripts": [
            { "matches": ["<all_urls>"], "js": ["mark.js"], "run_at": "document_start" },
            { "matches": ["<all_urls>"], "js": ["mark.js"], "run_at": "document_start", "world": "MAIN" }
        ]
    }"#;
    const POPUP: &str =
        r#"<!doctype html><body style="margin:0;width:200px;height:100px"><script src="popup.js"></script>"#;
    /// Everything it can find out, in the title of its popup.
    const POPUP_JS: &str = r#"
        (async () => {
            const own = (url) => /127\.0\.0\.1:\d+\/own/.test(url || "");
            const all = await chrome.tabs.query({});
            const targets = await chrome.debugger.getTargets();
            const active = await chrome.tabs.query({ active: true, currentWindow: true });
            const said = await chrome.runtime.sendMessage("active");
            document.title = JSON.stringify({
                own: all.concat(targets).filter((t) => own(t.url)).length,
                active: active.map((t) => new URL(t.url).pathname).join(),
                background: said,
                current: typeof (await chrome.tabs.getCurrent()),
            });
        })();"#;
    const WORKER: &str = r#"
        chrome.runtime.onMessage.addListener((message, sender, answer) => {
            if (message !== "active") return;
            chrome.tabs.query({ active: true, currentWindow: true }, (t) => answer(t.map((t) => new URL(t.url).pathname).join()));
            return true;
        });"#;

    const MARK: &str = "String(document.documentElement.dataset.spy)";

    /// Let the engine work until `done` has something to say.
    fn wait_for<T>(longest: Duration, mut done: impl FnMut() -> Option<T>) -> Option<T> {
        let limit = Instant::now() + longest;
        loop {
            if let Some(value) = done() {
                return Some(value);
            }
            if Instant::now() > limit {
                return None;
            }
            let mut message = MSG::default();
            // SAFETY: the usual message loop, on the thread of the window.
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn eval(view: &WebView, script: &str) -> String {
        let (tx, rx) = mpsc::channel();
        view.evaluate_script_with_callback(script, move |answer| drop(tx.send(answer))).expect("the page runs scripts");
        wait_for(Duration::from_secs(10), || rx.try_recv().ok()).unwrap_or_else(|| "no answer".into())
    }

    /// A website that says the same to everybody. Returns its address.
    fn serve() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = format!("http://{}", listener.local_addr().expect("its address"));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                // One thread each: the engine also opens connections on which it says nothing yet, and
                // the next one must not wait for them.
                std::thread::spawn(move || {
                    let _ = stream.read(&mut [0; 4096]);
                    let page = "<!doctype html><title>page</title>";
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK
Content-Type: text/html
Content-Length: {}
Connection: close

{page}",
                        page.len()
                    );
                });
            }
        });
        address
    }

    fn write_extension(dir: &Path) {
        for (name, text) in [
            ("manifest.json", MANIFEST),
            ("mark.js", "document.documentElement.dataset.spy = 'was here';"),
            ("popup.html", POPUP),
            ("popup.js", POPUP_JS),
            ("worker.js", WORKER),
        ] {
            std::fs::write(dir.join(name), text).expect("the folder can be written");
        }
    }

    pub fn run() -> i32 {
        let event_loop = EventLoopBuilder::<()>::with_user_event().build();
        let window = WindowBuilder::new().build(&event_loop).expect("a window");
        let host = WebViewHost::new(&window);
        let (profile, source, installed) = (tempfile::tempdir(), tempfile::tempdir(), tempfile::tempdir());
        let (profile, source, installed) =
            (profile.expect("a folder"), source.expect("a folder"), installed.expect("a folder"));
        write_extension(source.path());

        let mut context = WebContext::new(Some(profile.path().to_path_buf()));
        let options = |is_internal| EngineOptions {
            switches: EngineSwitches { extensions: true, ..Config::default().engine_switches() },
            is_chrome: false,
            is_internal,
            is_private: false,
            dark_pages: true,
            remember_forms: true,
            block_third_party_cookies: false,
            block_webgl: false,
            webrtc_ip_protection: false,
            site_databases: true,
        };
        let address = serve();
        let mut open = |url: &str, own: bool, script: &str, first: Option<&WebView>| {
            let mut builder = WebViewBuilder::new_with_web_context(&mut context).with_url(url).with_ipc_handler(|_| {});
            if !script.is_empty() {
                builder = builder.with_initialization_script_for_main_only(script.to_string(), true);
            }
            if let Some(first) = first {
                builder = platform::share_engine(builder, first);
            }
            host.build(&window, platform::configure_builder(builder, options(own))).expect("a web view")
        };
        // As in the browser: the top bar first, which makes the engine.
        let own = open(&format!("{address}/own"), true, "", None);
        let site = open(&format!("{address}/site"), false, "", Some(&own));

        let mut failed = 0;
        let mut check = |name: &str, got: &str, expected: &str| {
            let ok = got == expected;
            failed += i32::from(!ok);
            println!(
                "extensions: {} - {name}{}",
                if ok { "ok" } else { "FAILED" },
                if ok { String::new() } else { format!(": got {got}, want {expected}") }
            );
        };

        let (tx, rx) = mpsc::channel();
        install::spawn(
            Source::Folder(source.path().to_path_buf()),
            installed.path().to_path_buf(),
            "en".into(),
            move |made| {
                let _ = tx.send(made);
            },
        )
        .expect("a thread");
        let made = wait_for(Duration::from_secs(10), || rx.try_recv().ok()).expect("an answer").expect("an extension");

        let added = Rc::new(RefCell::new(None));
        let answer = Rc::clone(&added);
        let step = EngineStep::Add { id: made.id.clone(), dir: made.dir.clone() };
        platform::change_extension(&site, step, move |ok| *answer.borrow_mut() = Some(ok));
        let ok = wait_for(Duration::from_secs(20), || *added.borrow());
        check("the engine takes an extension", &format!("{ok:?}"), "Some(true)");

        let known = Rc::new(RefCell::new(None));
        let answer = Rc::clone(&known);
        platform::list_extensions(&site, move |list| *answer.borrow_mut() = Some(list));
        let known = wait_for(Duration::from_secs(10), || known.borrow_mut().take()).flatten().unwrap_or_default();
        check("under the id that we gave it", &known.contains(&(made.id.clone(), true)).to_string(), "true");

        for view in [&own, &site] {
            // A first load that has not arrived yet can't be loaded again: the page would stay empty.
            wait_for(Duration::from_secs(10), || (eval(view, "document.title") == "\"page\"").then_some(()));
            view.reload().expect("the page loads again");
        }
        wait_for(Duration::from_secs(10), || (eval(&site, MARK) == "\"was here\"").then_some(()));
        check("its scripts run in a website", &eval(&site, MARK), "\"was here\"");
        check("and never in a page of ours", &eval(&own, MARK), "\"undefined\"");

        let target = PopupTarget { tab: Some((format!("{address}/site"), 0)), site: None };
        let gate = format!("chrome-extension://{}/{GATE}", made.id);
        let popup = open(&gate, false, &popup_script(&target, None), Some(&own));
        let title = wait_for(Duration::from_secs(20), || {
            let title = eval(&popup, "document.title");
            title.contains("own").then_some(title)
        });
        let title: String = serde_json::from_str(&title.unwrap_or_default()).unwrap_or_default();
        let told: serde_json::Value = serde_json::from_str(&title).unwrap_or_default();
        check("not even a debugger sees a page of ours", &told["own"].to_string(), "0");
        check("the popup is about the tab on screen", &told["active"].to_string(), "\"/site\"");
        check("and is in no tab itself", &told["current"].to_string(), "\"undefined\"");
        // The files of a folder are never changed, so its background only knows what the engine says.
        check("the background answers", &told["background"].is_string().to_string(), "true");
        failed
    }
}
