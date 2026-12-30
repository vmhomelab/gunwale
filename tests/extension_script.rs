//! `compat.js`, which makes our views look like one window with tabs to an extension, run by WebKit's
//! script engine against a stand-in for the API of the engine: each tab is alone in a window of its own,
//! as in WebView2. The script is the same on every system.
#![cfg(target_os = "linux")]

use gunwale::extensions::{PopupTarget, background_script, popup_script};
use javascriptcore::{Context, ContextExt, ExceptionExt};

/// Three websites and what the engine says about them. `made`: the tabs that it was asked to open.
const ENGINE: &str = r#"
    var self = this, made = [], sent = [];
    var setTimeout = function (run) { Promise.resolve().then(run); };
    // The script engine alone doesn't know what an address is.
    function URL(address, base) {
        this.href = /^[a-z-]+:/.test(address) ? address : base + address;
        this.protocol = this.href.slice(0, this.href.indexOf(":") + 1);
    }
    var HOME = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";
    var open = [11, 12, 13].map(function (id, i) {
        var url = "https://" + "abc"[i] + ".example/";
        return { id: id, index: 0, windowId: 100 + id, active: true, highlighted: true, url: url };
    });
    function given(value, done) {
        if (done) done(value);
        return Promise.resolve(value);
    }
    function found(wanted) {
        return open.filter(function (tab) {
            return Object.keys(wanted).every(function (key) {
                if (key === "currentWindow" || key === "lastFocusedWindow") return tab.id === 12;
                return tab[key] === wanted[key];
            });
        }).map(function (tab) { return Object.assign({}, tab); });
    }
    var chrome = {
        runtime: {
            id: HOME.slice(19, -1),
            getURL: function (path) { return HOME + path; },
            getManifest: function () { return { options_ui: { page: "options.html" } }; },
            openOptionsPage: function () { throw new Error("the engine would ask in the name of a website"); },
            onMessage: { addListener: function () {} },
        },
        tabs: {
            query: function (wanted, done) { return given(found(wanted), done); },
            get: function (id, done) { return given(found({ id: id })[0], done); },
            getCurrent: function (done) { return given(open[0], done); },
            create: function (wanted, done) {
                made.push(wanted);
                open.push({ id: 20 + made.length, index: 0, windowId: 1, active: true, url: wanted.url });
                return given(undefined, done);
            },
        },
        windows: {
            get: function (id, done) { return given({ id: id }, done); },
            create: function (wanted, done) {
                made.push(wanted);
                return given(undefined, done);
            },
            getCurrent: function () {},
            getLastFocused: function () {},
        },
    };
    // The engine runs what waits after each piece of code: the answers are there at the end.
    var answers = {};
    function keep(name, promise) {
        promise.then(function (value) { answers[name] = value; }, function (e) { answers[name] = "failed: " + e; });
    }
"#;

/// Run `scenario` and compare what `look` says after everything that waits has ended.
fn run(script: &str, scenario: &str, look: &str, expected: &str) {
    let context = Context::new();
    let mut said = String::new();
    for (name, code) in [("engine", ENGINE), ("compat.js", script), ("scenario", scenario), ("look", look)] {
        said = context.evaluate_with_source_uri(code, name, 1).map(|v| v.to_string()).unwrap_or_default();
        if let Some(e) = context.exception() {
            panic!("{name}:{}: {}", e.line_number(), e.message().unwrap_or_default());
        }
    }
    assert_eq!(said, expected);
}

#[test]
fn a_tab_keeps_its_place_whatever_is_looked_for() {
    run(
        &background_script("m4rk"),
        r#"
        keep("all", chrome.tabs.query({}));
        keep("third", chrome.tabs.query({ url: "https://c.example/" }));
        keep("second", chrome.tabs.query({ index: 1 }));
        keep("front", chrome.tabs.query({ active: true, currentWindow: true }));
        keep("behind", chrome.tabs.query({ active: false }));
        keep("elsewhere", chrome.tabs.query({ currentWindow: false }));
        "#,
        r#"JSON.stringify(Object.keys(answers).sort().map(function (name) {
            return name + ":" + answers[name].map(function (t) {
                return t.id + "@" + t.index + (t.active ? "*" : "");
            }).join(",");
        }))"#,
        r#"["all:11@0,12@1*,13@2","behind:11@0,13@2","elsewhere:","front:12@1*","second:12@1*","third:13@2"]"#,
    );
}

#[test]
fn a_new_tab_page_is_the_active_tab_and_the_first_one() {
    run(
        &background_script("m4rk"),
        // No website is open.
        r#"
        open.length = 0;
        var place = function (tabs) { return tabs.map(function (t) { return t.id + "@" + t.index + t.url; }).join(); };
        keep("active", chrome.tabs.query({ active: true, currentWindow: true }).then(place));
        keep("first", chrome.tabs.query({ active: true, index: 0 }).then(place));
        keep("second", chrome.tabs.query({ active: true, index: 1 }).then(place));
        keep("behind", chrome.tabs.query({ active: false }).then(place));
        keep("site", chrome.tabs.query({ active: true, url: "https://a.example/" }).then(place));
        "#,
        r#"JSON.stringify([answers.active, answers.first, answers.second, answers.behind, answers.site])"#,
        r#"["-1@0chrome://newtab/","-1@0chrome://newtab/","","",""]"#,
    );
}

#[test]
fn the_background_says_who_it_is_when_it_opens_a_tab() {
    run(
        &background_script("m4rk"),
        r#"
        keep("a", chrome.tabs.create({ url: "https://d.example/?a=1&b=#c" })
            .then(function () { return chrome.tabs.create({ url: "page.html?x#y", active: false }); })
            .then(function () { return chrome.runtime.openOptionsPage(); })
            .then(function () { return chrome.windows.create({ url: "https://e.example/" }); })
            // Not for a website to see, and nothing that the browser would open.
            .then(function () { return chrome.tabs.create({ url: "about:blank" }); }));
        "#,
        r#"JSON.stringify(made.map(function (wanted) { return decodeURIComponent(wanted.url.replace(HOME, "")); }))"#,
        concat!(
            r#"["manifest.json#m4rk,1,https://d.example/?a=1&b=#c","#,
            r#""manifest.json#m4rk,0,chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/page.html?x#y","#,
            r#""manifest.json#m4rk,2,chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/options.html","#,
            r#""manifest.json#m4rk,1,https://e.example/","about:blank"]"#
        ),
    );
}

#[test]
fn a_popup_is_about_the_tab_on_screen_and_in_none_itself() {
    let target = PopupTarget { tab: Some(("https://b.example/".into(), 1)), site: None };
    run(
        // The page of the popup: the gate left the number of the tab for it.
        &format!(
            r#"
            var window = self, location = {{ href: "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html" }};
            var document = {{ documentElement: null, body: null }};
            var sessionStorage = {{ getItem: function () {{ return "12"; }} }};
            var ResizeObserver = function () {{ this.observe = function () {{}}; }};
            window.top = window; window.addEventListener = function () {{}};
            chrome.webview = {{ postMessage: function (text) {{ sent.push(text); }} }};
            {}"#,
            popup_script(&target, Some("options.html"))
        ),
        r#"
        keep("self", chrome.tabs.getCurrent().then(function (tab) { return typeof tab; }));
        function places(tabs) { return tabs.map(function (t) { return t.id + "@" + t.index; }).join(); }
        keep("front", chrome.tabs.query({ active: true, lastFocusedWindow: true }).then(places));
        // The view of the popup is the first one here, and no tab for anybody.
        keep("all", chrome.tabs.query({}).then(places));
        window.close();
        "#,
        r#"JSON.stringify([answers.self, answers.front, answers.all, sent])"#,
        r#"["undefined","12@0","12@0,13@1",["\"close\""]]"#,
    );
}
