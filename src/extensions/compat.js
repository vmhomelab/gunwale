// The engine takes each web view for a window with one tab, and has no toolbar. This makes that look
// to an extension like one window with all the tabs, where the person used the button in the toolbar.
//
// It runs in two places. In the view of a popup `popup` says what the browser knows:
//   address, order   the tab on screen: its address, and its place among all of them, oldest first
//   options          the page with the settings of the extension
//   site             the match pattern of that tab, for an extension that has to ask site by site:
//                    not before it touches the page, because many popups never do
// In the background of the extension `popup` is null: install.rs puts this file before its own. There
// `mark` tells the browser that it is the extension who wants a tab.
//
// A popup starts at the gate, which is only the manifest: there it finds out which tab it is about,
// tells the background, and then goes on to the page of the popup.
function (popup, mark) {
  "use strict";
  var api = self.chrome;
  if (!api || !api.runtime || !api.runtime.id || !api.tabs || !api.tabs.query) return;
  if (popup && (window !== window.top || !api.webview)) return;

  var GATE = api.runtime.getURL("manifest.json");
  var KEY = "compat-tab";
  var tabs = api.tabs;
  var windows = api.windows;
  var original = { query: tabs.query, get: tabs.get, getCurrent: tabs.getCurrent, getWindow: windows && windows.get };
  // What Chrome has instead when no website is open.
  var NO_SITE = {
    id: -1, index: 0, windowId: -1, active: true, highlighted: true, pinned: false, incognito: false,
    url: "chrome://newtab/", title: "", status: "complete",
  };

  // With a callback a call works in both versions of the manifest. No answer is `undefined`.
  function ask(call, object, args) {
    return new Promise(function (done) {
      if (typeof call !== "function") return done();
      try {
        call.apply(object, (args || []).concat(function (value) {
          void api.runtime.lastError;
          done(value);
        }));
      } catch (e) {
        done();
      }
    });
  }

  function wait(ms) {
    return new Promise(function (done) { setTimeout(done, ms); });
  }

  // Answer the way the caller wants it: with a callback, a promise, or both.
  function settle(answer, done) {
    if (typeof done === "function") answer.then(function (value) { done(value); });
    return answer;
  }

  var send = popup ? api.webview.postMessage.bind(api.webview) : null;

  // ------------------------------------------------------------------
  // May it work with the page? The engine asks the person, and remembers the answer for the site.
  // ------------------------------------------------------------------

  var site = popup && popup.site;
  var refused = [];
  var asking = Promise.resolve();

  // Only a page can ask. The engine wants a gesture for it: the browser passes on the click.
  function request(origins) {
    asking = asking.then(async function () {
      var wanted = { origins: [origins] };
      if (refused.indexOf(origins) >= 0 || (await ask(api.permissions.contains, api.permissions, [wanted]))) return;
      var allowed = await new Promise(function (done) {
        self.compatAsk = function () { ask(api.permissions.request, api.permissions, [wanted]).then(done); };
        send('"ask"');
      });
      self.compatAsk = null;
      send('"asked"');
      if (!allowed) refused.push(origins);
    });
    return asking;
  }

  // Before a call that needs the page of the tab `id`. A picture of it needs every site, not only one.
  async function allow(id, picture) {
    if (!site || !api.permissions) return;
    if (id !== undefined && id !== (await current()).id) return;
    var origins = picture ? "<all_urls>" : site;
    if (popup) return request(origins);
    if (!(await ask(api.permissions.contains, api.permissions, [{ origins: [origins] }]))) {
      await ask(api.runtime.sendMessage, api.runtime, [{ compatAllow: origins }]);
    }
  }

  if (popup && location.href === GATE) {
    gate();
    return;
  }

  // ------------------------------------------------------------------
  // The gate
  // ------------------------------------------------------------------

  async function gate() {
    var own = await ask(original.getCurrent, tabs);
    var all = ((await ask(original.query, tabs, [{}])) || []).filter(function (t) { return !own || t.id !== own.id; });
    all.sort(function (a, b) { return a.id - b.id; });
    // Without the permission no address is told: then the place says which one it is.
    var same = popup.address ? all.filter(function (t) { return t.url === popup.address; }) : [];
    var tab = same.length === 1 ? same[0] : all[popup.order] || same[0];
    if (popup.order < 0) tab = undefined;
    sessionStorage.setItem(KEY, String(tab ? tab.id : -1));

    var button = api.action || api.browserAction || api.pageAction;
    var page = button && (await ask(button.getPopup, button, [tab ? { tabId: tab.id } : {}]));
    // A click without a popup is for the page.
    if (!page && tab && site && api.permissions) await request(site);
    var message = { compatTab: tab ? tab.id : -1, compatClick: !page, compatSite: site };
    var told = await Promise.race([
      ask(api.runtime.sendMessage, api.runtime, [message]),
      wait(1500),
    ]);
    if (page) location.replace(page);
    else send(told && told.compatClicked ? '"close"' : '"nothing"');
  }

  // ------------------------------------------------------------------
  // Which tab is on screen, and which one is the popup itself
  // ------------------------------------------------------------------

  var current; // () -> the tab on screen
  var hidden; // () -> the id of the popup, which is no tab for anybody

  if (popup) {
    var about = Number(sessionStorage.getItem(KEY) || -1);
    var selfId = ask(original.getCurrent, tabs).then(function (t) { return t && t.id; });
    current = function () {
      return about < 0 ? Promise.resolve(NO_SITE) : ask(original.get, tabs, [about]).then(function (t) { return t || NO_SITE; });
    };
    hidden = function () { return selfId; };
    // Its background wants to work with the page.
    api.runtime.onMessage.addListener(function (message, sender, answer) {
      if (!message || typeof message !== "object" || !message.compatAllow || sender.id !== api.runtime.id || sender.tab) return;
      request(message.compatAllow === "<all_urls>" ? "<all_urls>" : site).then(function () { answer(true); });
      return true;
    });
  } else {
    var open = null; // { tab, popup } while a popup is open
    var recent = -1; // the tab of the last popup
    var clicks = [];
    var byId = async function (id) { return id < 0 ? undefined : ask(original.get, tabs, [id]); };
    current = async function () {
      if (open) {
        var still = open.popup === undefined ? undefined : await byId(open.popup);
        if (still && open) return (await byId(open.tab)) || NO_SITE;
        open = null;
      }
      var found = await ask(original.query, tabs, [{ active: true, lastFocusedWindow: true }]);
      // For a moment after a popup closed no window has the keyboard.
      return (found && found[0]) || (await byId(recent)) || NO_SITE;
    };
    hidden = function () { return Promise.resolve(open ? open.popup : undefined); };

    // First in line, so that the answer is this one.
    api.runtime.onMessage.addListener(function (message, sender, answer) {
      if (!message || typeof message !== "object" || !("compatTab" in message)) return;
      if (sender.id !== api.runtime.id || sender.url !== GATE) return;
      open = { tab: message.compatTab, popup: sender.tab && sender.tab.id };
      recent = open.tab;
      site = message.compatSite;
      if (message.compatClick) {
        // By its number: the view with the gate closes right away.
        byId(open.tab).then(function (tab) {
          clicks.forEach(function (listener) { listener(tab || NO_SITE, {}); });
        });
      }
      answer({ compatClicked: !!message.compatClick && clicks.length > 0 });
    });

    ["action", "browserAction", "pageAction"].forEach(function (name) {
      if (api[name] && api[name].onClicked) collect(api[name].onClicked, clicks);
    });

    // Another view has the keyboard: the person went to another tab.
    if (tabs.onActivated && windows && windows.onFocusChanged) {
      var activated = [];
      var last = -1;
      collect(tabs.onActivated, activated, function () {
        windows.onFocusChanged.addListener(async function (id) {
          if (id < 0) return;
          var found = await ask(original.query, tabs, [{ windowId: id }]);
          var tab = found && found[0];
          if (!tab || tab.id === last || tab.id === (open && open.popup) || tab.url === GATE) return;
          last = tab.id;
          activated.forEach(function (listener) { listener({ tabId: tab.id, windowId: tab.windowId }); });
        });
      });
    }
  }

  // Remember who listens to an event. `first` runs with the first one, while the worker starts: only
  // then the engine wakes it for that event later.
  function collect(event, listeners, first) {
    var add = event.addListener;
    var remove = event.removeListener;
    event.addListener = function (listener) {
      if (listeners.indexOf(listener) < 0) listeners.push(listener);
      if (first) first();
      first = null;
      return add.apply(event, arguments);
    };
    event.removeListener = function (listener) {
      var at = listeners.indexOf(listener);
      if (at >= 0) listeners.splice(at, 1);
      return remove.apply(event, arguments);
    };
  }

  // ------------------------------------------------------------------
  // Tabs and windows as Chrome has them
  // ------------------------------------------------------------------

  async function find(wanted) {
    wanted = wanted || {};
    var now = await current();
    var own = await hidden();
    var rest = Object.assign({}, wanted);
    if (rest.currentWindow === false || rest.lastFocusedWindow === false) return [];
    if (rest.windowId === -2 || rest.windowId === now.windowId) delete rest.windowId;
    var active = rest.active === undefined ? rest.highlighted : rest.active;
    ["currentWindow", "lastFocusedWindow", "active", "highlighted", "index"].forEach(function (key) { delete rest[key]; });

    // For the engine each tab is the first one of its window. Its place is the one among all of them,
    // whatever the extension looks for.
    var every = ((await ask(original.query, tabs, [{}])) || []).filter(function (t) { return t.id !== own; });
    every.sort(function (a, b) { return a.id - b.id; });
    var place = new Map(every.map(function (t, i) { return [t.id, i]; }));
    var all = every;
    if (Object.keys(rest).length) {
      all = ((await ask(original.query, tabs, [rest])) || []).filter(function (t) { return place.has(t.id); });
      all.sort(function (a, b) { return a.id - b.id; });
    }
    all.forEach(function (t) {
      t.index = place.get(t.id);
      t.active = t.highlighted = t.id === now.id;
      if (now.id >= 0) t.windowId = now.windowId;
    });
    // Without a website on screen the active tab is one that the engine doesn't have.
    if (active === true && now.id < 0 && !Object.keys(rest).length) all = [Object.assign({}, now)];
    if (typeof wanted.index === "number") all = all.filter(function (t) { return t.index === wanted.index; });
    return typeof active === "boolean" ? all.filter(function (t) { return t.active === active; }) : all;
  }

  tabs.query = function (wanted, done) { return settle(find(wanted), done); };

  // Without a tab these mean the active one, which would be the popup.
  ["reload", "update", "executeScript", "insertCSS", "removeCSS", "goBack", "goForward", "duplicate", "detectLanguage",
    "getZoom", "setZoom", "getZoomSettings", "setZoomSettings", "captureVisibleTab"].forEach(function (name) {
    var call = tabs[name];
    if (typeof call !== "function") return;
    tabs[name] = function () {
      var args = Array.prototype.slice.call(arguments);
      var picture = name === "captureVisibleTab";
      var touches = picture || name === "executeScript" || name === "insertCSS" || name === "removeCSS";
      if (typeof args[0] === "number" && args[0] !== -2) {
        if (!touches || !site) return call.apply(tabs, args);
        return allow(picture ? undefined : args[0], picture).then(function () { return call.apply(tabs, args); });
      }
      if (args.length && (args[0] == null || args[0] === -2)) args.shift();
      return (touches ? allow(undefined, picture) : Promise.resolve()).then(current).then(function (tab) {
        return call.apply(tabs, [picture ? tab.windowId : tab.id].concat(args));
      });
    };
  });

  var scripting = api.scripting;
  ["executeScript", "insertCSS", "removeCSS"].forEach(function (name) {
    var call = scripting && scripting[name];
    if (typeof call !== "function") return;
    scripting[name] = function (injection) {
      var args = arguments;
      if (!site) return call.apply(scripting, args);
      return allow(injection && injection.target && injection.target.tabId).then(function () { return call.apply(scripting, args); });
    };
  });

  // The browser makes the tabs, so the engine has none to give back: wait until the new one is there.
  async function newTab(make) {
    var before = ((await ask(original.query, tabs, [{}])) || []).map(function (t) { return t.id; });
    var made = await make();
    for (var i = 0; !made && i < 30; i++) {
      await wait(100);
      made = ((await ask(original.query, tabs, [{}])) || []).find(function (t) { return before.indexOf(t.id) < 0; });
    }
    return made;
  }

  // For the background the engine tells the browser that the website on screen asks for the tab, and
  // that nobody clicked: that is refused. The gate with the mark in it says who it is, which no website
  // knows, and carries the address (`ExtensionStore::tab_to_open`). `where` is one of these:
  var BEHIND = 0, FRONT = 1, OPEN_ONE = 2; // the last: the tab that has the page already, if there is one
  function marked(address, where) {
    if (!mark || typeof address !== "string") return address;
    var url;
    try { url = new URL(address, api.runtime.getURL("")); } catch (e) { return address; }
    if (!/^(https?|chrome-extension):$/.test(url.protocol)) return address;
    return GATE + "#" + [mark, where, encodeURIComponent(url.href)].join(",");
  }

  // A new tab belongs to the window of the tab on screen, never to a popup that is about to close.
  var create = tabs.create;
  function createHere(wanted, where) {
    return current().then(function (now) {
      var options = Object.assign({}, wanted);
      if (now.id >= 0) options.windowId = now.windowId;
      if (options.url) options.url = marked(options.url, where);
      return ask(create, tabs, [options]);
    });
  }
  tabs.create = function (wanted, done) {
    var behind = wanted && (wanted.active === false || wanted.selected === false);
    return settle(newTab(function () { return createHere(wanted, behind ? BEHIND : FRONT); }), done);
  };

  if (windows) {
    // A window of an extension opens as a tab.
    var createWindow = windows.create;
    windows.create = function (wanted, done) {
      if (typeof wanted === "function") {
        done = wanted;
        wanted = {};
      }
      var options = Object.assign({}, wanted);
      if (Array.isArray(options.url)) options.url = options.url.map(function (url) { return marked(url, FRONT); });
      else if (options.url) options.url = marked(options.url, FRONT);
      return settle(newTab(function () {
        return ask(createWindow, windows, [options]).then(function (made) { return made && made.tabs && made.tabs[0]; });
      }).then(async function (tab) {
        if (!tab) return undefined;
        var made = (await ask(original.getWindow, windows, [tab.windowId])) || { id: tab.windowId };
        made.tabs = [tab];
        return made;
      }), done);
    };

    ["getCurrent", "getLastFocused"].forEach(function (name) {
      var call = windows[name];
      windows[name] = function (info, done) {
        if (typeof info === "function") {
          done = info;
          info = null;
        }
        var options = info ? [info] : [];
        return settle(current().then(async function (tab) {
          if (tab.id < 0) return ask(call, windows, options);
          var found = await ask(original.getWindow, windows, [tab.windowId].concat(options));
          if (!found) return found;
          found.type = "normal";
          found.focused = true;
          if (found.tabs) found.tabs = await find({});
          return found;
        }), done);
      };
    });
  }

  // The background looks for the popup in the list of its pages.
  var extension = api.extension;
  if (extension && extension.getViews && typeof window === "object") {
    var getViews = extension.getViews;
    extension.getViews = function (wanted) {
      var kind = wanted && wanted.type;
      var is_popup = function (view) {
        try { return !!view.compatPopup; } catch (e) { return false; }
      };
      if (kind !== "popup" && kind !== "tab") return getViews.apply(extension, arguments);
      return getViews.call(extension).filter(function (view) {
        return is_popup(view) === (kind === "popup") && view !== (extension.getBackgroundPage && extension.getBackgroundPage());
      });
    };
  }
  var manifest = api.runtime.getManifest();
  var settings = (manifest.options_ui && manifest.options_ui.page) || manifest.options_page;
  if (mark && settings && api.runtime.openOptionsPage) {
    api.runtime.openOptionsPage = function (done) {
      return settle(createHere({ url: api.runtime.getURL(settings) }, OPEN_ONE).then(function () {}), done);
    };
  }
  if (!popup) return;

  // ------------------------------------------------------------------
  // The page of the popup
  // ------------------------------------------------------------------

  Object.defineProperty(window, "compatPopup", { value: true });
  // The engine would end the page at once, with whatever its background is still doing for it.
  window.close = function () { send('"close"'); };
  // A popup is in no tab: that is how a page finds out that it is one.
  tabs.getCurrent = function (done) { return settle(Promise.resolve(), done); };

  if (popup.options && api.runtime.openOptionsPage) {
    api.runtime.openOptionsPage = function (done) {
      window.open(api.runtime.getURL(popup.options));
      return settle(Promise.resolve(), done);
    };
  }

  // The size that the page wants: as narrow as its content allows, as in Chrome.
  var told = "";
  function measure() {
    var root = document.documentElement;
    var body = document.body;
    if (!root || !body) return;
    var style = root.style;
    var before = [style.getPropertyValue("width"), style.getPropertyPriority("width")];
    style.setProperty("width", "max-content", "important");
    var width = Math.ceil(Math.max(root.getBoundingClientRect().width, body.scrollWidth > body.clientWidth ? body.scrollWidth : 0));
    style.setProperty("width", Math.min(width, 800) + "px", "important");
    var height = Math.ceil(Math.max(root.getBoundingClientRect().height, body.scrollHeight));
    if (before[0]) style.setProperty("width", before[0], before[1]);
    else style.removeProperty("width");
    var size = JSON.stringify({ width: width, height: height });
    if (width > 0 && height > 0 && size !== told) send(told = size);
  }
  // Not before the page is there: what it shows while it loads has another size.
  function watch() {
    if (told) return;
    measure();
    var sizes = new ResizeObserver(measure);
    sizes.observe(document.documentElement);
    if (document.body) sizes.observe(document.body);
    // A page that is not on screen yet gets no news of its sizes.
    [60, 200, 500, 1200].forEach(function (ms) { setTimeout(measure, ms); });
  }
  window.addEventListener("load", function () { setTimeout(watch, 0); }, { once: true });
  setTimeout(watch, 800);

  // After the page had its turn: Escape may close a menu of its own.
  window.addEventListener("keydown", function (e) {
    if (e.isTrusted && e.key === "Escape" && !e.defaultPrevented) send('"close"');
  });
}
