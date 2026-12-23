// Prevents additional console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::fs;

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Keeps helper processes (schtasks, PowerShell) from flashing a console
/// window. Same value as winapi's CREATE_NO_WINDOW.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder},
    Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WindowEvent,
};
use tauri_plugin_autostart::MacosLauncher;

#[cfg(debug_assertions)]
fn agent_debug_log(hypothesis_id: &str, location: &str, message: &str, data: serde_json::Value) {
    let _ = (hypothesis_id, location, message, data);
}

#[cfg(not(debug_assertions))]
fn agent_debug_log(_hypothesis_id: &str, _location: &str, _message: &str, _data: serde_json::Value) {}

const SIDEBAR_W: f64 = 56.0;
const URLBAR_H: f64 = 32.0;
const DEFAULT_COLD_UNLOAD_SECS: u64 = 180;
/// Chrome-shaped user agent carrying the REAL engine major version.
///
/// It used to be pinned to Chrome/131 while the WebView2 engine (156 by
/// 2026-11) reports its true version in the Sec-CH-UA client hints. That
/// mismatch is a textbook automated-browser signal; X refused the login with
/// "Sorry, you are not allowed to log in at this time" on 2026-11-04.
/// The Chrome shape is kept because WhatsApp Web gates on a Chrome UA.
fn chrome_ua() -> &'static str {
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| {
        let major = webview2_major_version().unwrap_or(131);
        format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
        )
    })
}

#[cfg(windows)]
fn webview2_major_version() -> Option<u32> {
    use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
    use windows::core::{PCWSTR, PWSTR};
    let mut out = PWSTR::null();
    unsafe {
        GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut out).ok()?;
        if out.is_null() {
            return None;
        }
        // e.g. "156.0.4314.58" (a channel suffix may follow a space)
        let v = out.to_string().ok()?;
        v.split('.').next()?.trim().parse().ok()
    }
}

#[cfg(not(windows))]
fn webview2_major_version() -> Option<u32> {
    None
}

fn exe_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Root folder holding all Tabburrito user data (WebView2 profiles, sessions, prefs).
///
/// Installed mode (default): `%LOCALAPPDATA%\Tabburrito\TabburritoWebViewData`.
/// User data MUST NOT live next to the exe by default. It previously did, and
/// because the release exe sat inside `build\cargo-target-webview2\release\`,
/// a routine cargo/target cleanup destroyed every logged-in session (2026-08-04).
/// Keeping data under LOCALAPPDATA makes that class of loss structurally impossible
/// and lets the installer replace the exe without touching sessions.
///
/// Portable mode (opt-in): create a file named `portable.txt` next to the exe.
/// Data then lives in `<exe-dir>\TabburritoWebViewData` for USB-stick use. Only do
/// this when the exe is in a stable folder that no build system will ever clean.
fn data_root() -> std::path::PathBuf {
    if exe_dir().join("portable.txt").exists() {
        return exe_dir().join("TabburritoWebViewData");
    }

    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(exe_dir)
        .join("Tabburrito")
        .join("TabburritoWebViewData")
}

/// Move pre-2026-08-04 exe-adjacent session data into the installed location, once.
///
/// Only runs when the new root does not yet exist, so it can never clobber live
/// sessions. Best-effort: a failure here costs a re-login, never data already in place.
fn migrate_legacy_data_dir() {
    if exe_dir().join("portable.txt").exists() {
        return;
    }

    let legacy = exe_dir().join("TabburritoWebViewData");
    let target = data_root();

    if !legacy.is_dir() || target.exists() || legacy == target {
        return;
    }

    if let Some(parent) = target.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }

    // Rename is atomic on the same volume; fall back to a copy across volumes.
    if std::fs::rename(&legacy, &target).is_ok() {
        return;
    }

    if copy_dir_recursive(&legacy, &target).is_err() {
        let _ = std::fs::remove_dir_all(&target);
    }
}

fn copy_dir_recursive(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn webview_data_dir() -> std::path::PathBuf {
    data_root().join("main")
}

fn shell_webview_data_dir() -> std::path::PathBuf {
    data_root().join("shell")
}

#[cfg(windows)]
fn show_save_file_dialog(
    suggested_name: &str,
    initial_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[repr(C)]
    struct OpenFilenameW {
        l_struct_size: u32,
        hwnd_owner: *mut core::ffi::c_void,
        h_instance: *mut core::ffi::c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *mut core::ffi::c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut core::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetSaveFileNameW(ofn: *mut OpenFilenameW) -> i32;
    }

    const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_EXPLORER: u32 = 0x0008_0000;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const MAX_PATH_BUF: usize = 32768;

    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let mut file_buf: Vec<u16> = vec![0; MAX_PATH_BUF];
    let suggested_wide: Vec<u16> = std::ffi::OsStr::new(suggested_name)
        .encode_wide()
        .collect();
    let copy_len = suggested_wide.len().min(MAX_PATH_BUF - 1);
    file_buf[..copy_len].copy_from_slice(&suggested_wide[..copy_len]);

    let title = to_wide("Save As");
    let filter = to_wide("All Files (*.*)\0*.*");
    let initial_dir_wide = initial_dir.map(|p| {
        std::ffi::OsStr::new(p)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    });

    let mut ofn = OpenFilenameW {
        l_struct_size: std::mem::size_of::<OpenFilenameW>() as u32,
        hwnd_owner: std::ptr::null_mut(),
        h_instance: std::ptr::null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: MAX_PATH_BUF as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: initial_dir_wide
            .as_ref()
            .map(|v| v.as_ptr())
            .unwrap_or(std::ptr::null()),
        lpstr_title: title.as_ptr(),
        flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        l_cust_data: 0,
        lpfn_hook: std::ptr::null_mut(),
        lp_template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };

    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }

    let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path = std::ffi::OsString::from_wide(&file_buf[..len]);
    Some(std::path::PathBuf::from(path))
}

#[cfg(not(windows))]
fn show_save_file_dialog(
    _suggested_name: &str,
    _initial_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    None
}

struct Service {
    id: &'static str,
    url: &'static str,
    keep_loaded: bool,
    internal_hosts: &'static [&'static str],
}

const SERVICES: &[Service] = &[
    Service {
        id: "whatsapp",
        url: "https://web.whatsapp.com",
        keep_loaded: true,
        internal_hosts: &["web.whatsapp.com", "whatsapp.net"],
    },
    Service {
        id: "messenger",
        url: "https://www.messenger.com",
        keep_loaded: false,
        internal_hosts: &["messenger.com", "facebook.com"],
    },
    Service {
        id: "linkedin",
        url: "https://www.linkedin.com/feed/",
        keep_loaded: false,
        internal_hosts: &["linkedin.com"],
    },
    Service {
        id: "bluesky",
        url: "https://bsky.app",
        keep_loaded: false,
        internal_hosts: &["bsky.app"],
    },
    Service {
        id: "x",
        url: "https://x.com/home",
        keep_loaded: false,
        internal_hosts: &["x.com", "twitter.com"],
    },
    Service {
        id: "calendar",
        url: "https://accounts.google.com/ServiceLogin?continue=https://calendar.google.com/calendar/u/0/r?hl%3Den&hl=en",
        keep_loaded: true,
        internal_hosts: &["accounts.google.com", "calendar.google.com"],
    },
];

// LinkedIn ad/noise blocker — JS-based, replicates uBlock Origin approach:
//   span:has-text(Promoted):upward(div.relative)
// LinkedIn wraps every feed item in <div class="relative">, so we find
// any span containing the keyword text and walk up to the nearest div.relative
const LINKEDIN_ADBLOCK_JS: &str = r#"
(function() {
    'use strict';

    const CSS = `
        [data-tb-hidden="1"] {
            display: none !important;
            height: 0 !important;
            overflow: hidden !important;
        }
        .ad-banner-container, [data-ad-banner], .premium-upsell-link,
        .feed-follows-module, .news-module, .feed-shared-news-module {
            display: none !important;
        }
    `;

    const MARKER_TEXTS = new Set([
        'promoted',
        'suggested',
        'recommended for you',
        'events recommended for you',
        'jobs recommended for you',
        "today's top courses",
        'linkedin news',
        'take a break with a linkedin puzzle',
        'grow your career',
    ]);

    function injectCSS() {
        if (!document.getElementById('tb-li-css')) {
            const s = document.createElement('style');
            s.id = 'tb-li-css';
            s.textContent = CSS;
            (document.head || document.documentElement).appendChild(s);
        }
    }

    // A single feed post is wrapped in a div whose componentkey contains
    // "FeedType" (e.g. FeedType_MAIN_FEED_RELEVANCE) in the current LinkedIn DOM.
    // Older layouts used .feed-shared-update-v2 / article / urn:li:activity ids.
    // NOTE: the hashed class names (._297bc8a0 …) are volatile and intentionally
    // not matched on; only the semantic componentkey / urn anchors are.
    const POST_SELECTOR =
        '[componentkey*="FeedType"], .feed-shared-update-v2, .feed-shared-update, ' +
        '.fie-impression-container, article[data-id*="urn:li:activity"], ' +
        '[data-id*="urn:li:activity"], [data-id*="urn:li:aggregate"], [data-urn*="urn:li:activity"]';
    // Counts only top-level post wrappers — used to bound the blast radius.
    const POST_COUNT_SELECTOR =
        '[componentkey*="FeedType"], .feed-shared-update-v2, article[data-id*="urn:li:activity"]';

    function feedPostCount() {
        return document.querySelectorAll(POST_COUNT_SELECTOR).length;
    }
    function hiddenPostCount() {
        return document.querySelectorAll(
            '[componentkey*="FeedType"][data-tb-hidden="1"], ' +
            '.feed-shared-update-v2[data-tb-hidden="1"], ' +
            'article[data-id*="urn:li:activity"][data-tb-hidden="1"]'
        ).length;
    }

    // Resolve a marker element to the SINGLE post that contains it. We take the
    // nearest post wrapper (never climb past it) and refuse any candidate that
    // itself wraps two or more posts (a "Suggested" section / carousel). This
    // makes it structurally impossible to hide the whole stream from one marker.
    function findContainer(el) {
        const c = el.closest?.(POST_SELECTOR);
        if (!c || c.closest('aside, nav, header, footer')) return null;
        // A reshare embeds one nested post; a section embeds several. Allow <= 1.
        const nested = c.querySelectorAll(POST_COUNT_SELECTOR).length;
        if (nested >= 2) return null;
        return c;
    }

    let warnedCap = false;
    function hideFromMarker(el) {
        const c = findContainer(el);
        if (!c || c.closest('[data-tb-hidden="1"]')) return;
        // Circuit breaker: never let hidden posts exceed 60% of the loaded feed.
        // If a selector ever starts matching organic posts, this protects the
        // feed instead of blanking it (the regression this code path caused).
        const total = feedPostCount();
        if (total > 0 && hiddenPostCount() >= Math.max(4, Math.floor(total * 0.6))) {
            if (!warnedCap) {
                console.warn('[Tabburrito] feed-hide cap reached — skipping to protect feed (possible false match)');
                warnedCap = true;
            }
            return;
        }
        hide(c);
    }

    // Labels come as "Promoted", "Promoted by X", and (2026-11) compound
    // forms such as "Promoted • Partnership with Zipify" or
    // "with 2 others • Promoted". Split on the bullet and test each part.
    function isBlockedMarkerText(txt) {
        if (MARKER_TEXTS.has(txt) || txt.includes('sponsored content')) return true;
        const parts = txt.split(/\s*[•·]\s*/);
        for (const part of parts) {
            if (part === 'promoted' || part.startsWith('promoted by')) return true;
        }
        return false;
    }

    function hide(el) {
        if (!el || el.getAttribute('data-tb-hidden') === '1') return;
        el.setAttribute('data-tb-hidden', '1');
        hideCount++;
    }

    let hideCount = 0;

    function scan() {
        warnedCap = false;
        // Strategy 1: TreeWalker — find text nodes that are exactly labels
        // Only match short text nodes (< 40 chars) to avoid body text false positives
        if (document.body) {
            const walker = document.createTreeWalker(
                document.body, NodeFilter.SHOW_TEXT, null
            );
            let textNode;
            while (textNode = walker.nextNode()) {
                const raw = textNode.textContent.trim();
                if (!raw || raw.length > 40) continue;
                const txt = raw.toLowerCase();
                if (isBlockedMarkerText(txt)) {
                    const parent = textNode.parentElement;
                    if (!parent) continue;
                    hideFromMarker(parent);
                }
            }
        }

        // Strategy 2: Find short <p> and <span> label elements
        // The "Promoted" / "Promoted by X" label is always a short element (< 80 chars)
        // This avoids hiding posts where someone writes "I got promoted" in the body
        document.querySelectorAll('p, span').forEach(el => {
            const txt = el.textContent.trim();
            if (txt.length > 80) return; // skip long text — it's post body, not a label
            const lower = txt.toLowerCase();
            if (isBlockedMarkerText(lower)) {
                hideFromMarker(el);
            }
        });

        // Strategy 3: Sponsored marker classes are sometimes attached to a
        // nested header/label instead of the whole post.
        document.querySelectorAll(
            '.feed-shared-update-v2--e-promoted, .is-promoted, [class*="--is-sponsored"], [data-sponsored="true"]'
        ).forEach(hideFromMarker);

        // Strategy 4: Right sidebar ads
        document.querySelectorAll('aside .artdeco-card:not([data-tb-hidden="1"])').forEach(card => {
            const txt = card.textContent.toLowerCase();
            if ((txt.includes('job search') && txt.includes('powered by')) ||
                txt.includes('explore jobs') || card.querySelector('iframe')) {
                hide(card);
            }
        });
    }

    injectCSS();

    // Debounced observer — pauses during scan to prevent cascading
    let timer;
    let paused = false;
    const obs = new MutationObserver(() => {
        if (paused) return;
        clearTimeout(timer);
        timer = setTimeout(() => {
            paused = true;
            scan();
            setTimeout(() => { paused = false; }, 500);
        }, 300);
    });
    function start() {
        if (document.body) {
            obs.observe(document.body, { childList: true, subtree: true });
            scan();
        } else {
            setTimeout(start, 50);
        }
    }
    start();

    // Safety net — not too aggressive
    setInterval(() => {
        paused = true;
        scan();
        setTimeout(() => { paused = false; }, 500);
    }, 5000);

    console.log('[Tabburrito] LinkedIn blocker active');
})();
"#;

// LinkedIn feed focus — hides two kinds of home-feed post that carry no
// "Promoted" label, so the blocker above cannot see them:
//   1. "stranger": the author is someone you do not follow (the post has a
//      "Follow <author>" button) and nobody you know liked, reposted or
//      commented on it (no context line above the author's name);
//   2. "followed-by": the context line says who one of your contacts
//      follows ("Followed by X").
// Separate from the ad blocker and switchable without a reload
// (Settings → LinkedIn). Home feed only, so a stranger's profile page
// still shows their posts. DOM-volatility policy matches
// LINKEDIN_ADBLOCK_JS: aria-labels and visible text only, never hashed
// class names; one post per decision (a wrapper holding two posts'
// menus is refused). Verified on the live feed 2026-11-27.
const LINKEDIN_FEED_FOCUS_JS: &str = r#"
(function() {
    'use strict';
    if (window.__tbLiFocusInstalled) return;
    window.__tbLiFocusInstalled = true;
    if (window.__tbLiFocusOn === undefined) window.__tbLiFocusOn = true;

    const MENU_PREFIX = 'Open control menu for post by ';
    const POST_SELECTOR =
        '[componentkey*="FeedType"], .feed-shared-update-v2, ' +
        'article[data-id*="urn:li:activity"], [data-id*="urn:li:activity"]';
    const FOLLOWS_RE = /^followed by\b|\bfollows\b/i;

    if (!document.getElementById('tb-li-focus-css')) {
        const s = document.createElement('style');
        s.id = 'tb-li-focus-css';
        s.textContent = '[data-tb-why] { display: none !important; }';
        (document.head || document.documentElement).appendChild(s);
    }

    function onHomeFeed() {
        const p = location.pathname;
        return p === '/feed/' || p === '/feed';
    }

    // Returns 'followed-by', 'stranger', 'keep', or null (not rendered yet).
    function classify(post, author) {
        const lines = (post.innerText || '').split('\n').map(s => s.trim()).filter(Boolean);
        const idx = lines.indexOf(author);
        if (idx < 0) return null;
        // The post's own heading ("Feed post") sits above the author too.
        const h = post.querySelector('h1, h2, h3, h4, h5, h6');
        const heading = h ? (h.innerText || '').trim() : '';
        const context = lines.slice(0, idx).filter(l => l !== heading);
        // Each context line on its own: a short "Followed by X" / "X follows Y" line.
        if (context.length) {
            return context.some(l => l.length <= 160 && FOLLOWS_RE.test(l)) ? 'followed-by' : 'keep';
        }
        const follow = [...post.querySelectorAll('button[aria-label]')]
            .some(b => b.getAttribute('aria-label') === 'Follow ' + author);
        return follow ? 'stranger' : 'keep';
    }

    function scan() {
        if (!window.__tbLiFocusOn || !onHomeFeed()) return;
        const menus = document.querySelectorAll('button[aria-label^="' + MENU_PREFIX + '"]');
        for (const menu of menus) {
            const author = menu.getAttribute('aria-label').slice(MENU_PREFIX.length).trim();
            const post = menu.closest(POST_SELECTOR);
            if (!author || !post || post.closest('aside, nav, header, footer')) continue;
            // Already hidden by the ad blocker: nothing to decide.
            if (post.closest('[data-tb-hidden="1"]')) continue;
            // LinkedIn may reuse a post element for another author: drop the old
            // verdict first, or a post this filter hid would stay hidden unread.
            const seen = post.getAttribute('data-tb-focus');
            if (seen !== null && seen !== author) {
                post.removeAttribute('data-tb-focus');
                post.removeAttribute('data-tb-why');
            }
            // Hidden by something else (e.g. the language filter): its text
            // has no line breaks to read, and it is not on screen anyway.
            if (!post.getClientRects().length) continue;
            if (post.getAttribute('data-tb-focus') === author) continue;
            // One post only: refuse a wrapper that holds two posts' menus.
            if (post.querySelectorAll('button[aria-label^="' + MENU_PREFIX + '"]').length > 1) continue;
            const kind = classify(post, author);
            if (!kind) continue;
            post.setAttribute('data-tb-focus', author);
            if (kind === 'keep') post.removeAttribute('data-tb-why');
            else post.setAttribute('data-tb-why', kind);
        }
        breaker();
    }

    // Circuit breaker. Hiding most of the feed is normal here (about 70% on the
    // live feed, 2026-11-27), so the ad blocker's 60% cap does not fit. But if
    // nearly every checked post is hidden, the rule has misread the page:
    // show everything again and stop until the switch is toggled.
    let tripped = false;
    function breaker() {
        const checked = document.querySelectorAll('[data-tb-focus]').length;
        const hidden = document.querySelectorAll('[data-tb-focus][data-tb-why]').length;
        if (checked >= 10 && hidden / checked > 0.9) {
            tripped = true;
            window.__tbLiFocusOn = false;
            document.querySelectorAll('[data-tb-why]').forEach(el => el.removeAttribute('data-tb-why'));
            console.warn('[Tabburrito] feed focus paused: ' + hidden + ' of ' + checked +
                ' posts matched, which means the page was misread');
        }
    }

    window.__tbSetLiFocus = function(on) {
        window.__tbLiFocusOn = !!on;
        tripped = false;
        document.querySelectorAll('[data-tb-focus]').forEach(el => {
            el.removeAttribute('data-tb-focus');
            el.removeAttribute('data-tb-why');
        });
        if (window.__tbLiFocusOn) scan();
    };

    window.__tbLiFocusStats = function() {
        const out = { stranger: 0, 'followed-by': 0, checked: 0, tripped };
        document.querySelectorAll('[data-tb-focus]').forEach(el => {
            out.checked++;
            const w = el.getAttribute('data-tb-why');
            if (w) out[w]++;
        });
        return out;
    };

    let timer;
    const obs = new MutationObserver(() => {
        clearTimeout(timer);
        timer = setTimeout(scan, 300);
    });
    function start() {
        if (!document.body) { setTimeout(start, 50); return; }
        obs.observe(document.body, { childList: true, subtree: true });
        scan();
    }
    start();
    setInterval(scan, 5000);
    console.log('[Tabburrito] LinkedIn feed focus active');
})();
"#;

fn linkedin_focus_eval_js(on: bool) -> String {
    let mut js = String::with_capacity(LINKEDIN_FEED_FOCUS_JS.len() + 128);
    js.push_str(&format!("window.__tbLiFocusOn = {on};\n"));
    js.push_str(LINKEDIN_FEED_FOCUS_JS);
    js.push_str(&format!(
        "\nif (typeof window.__tbSetLiFocus === 'function') window.__tbSetLiFocus({on});"
    ));
    js
}

// Cookie / consent banner suppressor — injected into EVERY service tab at
// document start, in every frame (CMPs usually live in an iframe).
//
// WebView2 has no uBlock-style filter engine, and a static selector list is not
// enough on its own: LinkedIn's "LinkedIn respects your privacy" bar reappears
// on most loads no matter what was stored last time, and its wrapper classes
// are per-build hashes. So this does two things, in order:
//
//   1. clicks an unambiguous reject/decline control inside a CONFIRMED consent
//      container, so the site itself records the privacy-preserving choice;
//   2. hides the container regardless, so it never shows even when the site
//      ignores the click.
//
// Blast-radius rules — the reason this is not a one-line selector:
//
//   * a container only qualifies if its own text carries a cookie/consent
//     phrase. A reject-shaped button is NOT enough on its own: Messenger
//     message requests and LinkedIn invitations have "Decline"/"Ignore"
//     buttons, and clicking those would silently refuse a real person.
//   * we never hide a container that would leave the page with less than
//     MIN_REMAINING characters of other text. That shape is a full-page
//     consent gate (Google's "Before you continue to Google" interstitial),
//     and hiding it leaves a blank tab instead of a working service.
//   * we never touch a container that holds a password field — sign-in pages
//     mention cookies in their footers.
//   * scroll-lock is only released for containers that actually looked modal.
//
// DOM-volatility policy matches LINKEDIN_ADBLOCK_JS: semantic anchors only
// (visible text, aria-label, role) plus the stable product ids of the major
// consent platforms. No hashed class names.
const COOKIE_CONSENT_JS: &str = r#"
(function() {
    'use strict';
    if (window.__tbConsentKiller) return;
    window.__tbConsentKiller = true;

    // Stable product identifiers of the mainstream consent platforms
    // (OneTrust, Cookiebot, Usercentrics, Didomi, Quantcast, Sourcepoint,
    // Osano, Google Funding Choices, cookieconsent, TrustArc). These are
    // product-level ids, not per-build hashes.
    const CMP_SELECTOR = [
        '#onetrust-consent-sdk', '#onetrust-banner-sdk', '.onetrust-pc-dark-filter',
        '#CybotCookiebotDialog', '#CybotCookiebotDialogBodyUnderlay',
        '#usercentrics-root', '#usercentrics-button',
        '#didomi-host', '.didomi-consent-popup',
        '.qc-cmp2-container', '.qc-cmp-cleanslate',
        '.fc-consent-root',
        '.osano-cm-window', '.osano-cm-dialog',
        '[id^="sp_message_container"]',
        '.truste_overlay', '.truste_box_overlay',
        '.cc-window.cc-banner', '.cookie-consent-banner', '.cookie-notice-container'
    ].join(',');

    const CSS =
        CMP_SELECTOR + ' { display: none !important; }\n' +
        '[data-tb-consent="hidden"] { display: none !important; }';

    // Lower-cased substrings that mark text as a consent PROMPT, i.e. copy that
    // states what the site does with cookies. A mere reference to the policy
    // ("see our Cookie Policy", "Your Privacy Choices" in a footer) is
    // deliberately NOT here: Codex, 2026-08-12, showed that treating a mention
    // as a prompt lets an ordinary dialog carrying that sentence plus an
    // Accept/Decline pair be hidden and its Decline pressed.
    const PHRASES = [
        'respects your privacy', 'value your privacy',
        'we use cookies', 'use cookies', 'uses cookies', 'using cookies',
        'cookies and similar technologies', 'cookies & similar technologies',
        'accept cookies', 'essential cookies', 'non-essential cookies',
        'consent to the use of cookies', 'store cookies', 'place cookies'
    ];

    // "Reject", "Reject all", "Decline optional cookies", "Essential only",
    // "Continue without accepting" (the EU-style refusal label), …
    // The WHOLE label has to be made of consent words: "Decline invitation" or
    // "Decline call" is an action on the user's own data, never a cookie choice.
    const REJECT_RE = /^(i\s+)?(reject|decline|refuse|deny|disagree)(\s+(all|any|the|these|of|use|to|and|&|optional|other|additional|tracking|analytics|advertising|marketing|third[- ]party|non[- ]?essential|non[- ]?necessary|unnecessary|cookies?|consent|close|continue))*[.!]?$|^(only\s+)?(strictly\s+)?(necessary|essential)(\s+cookies)?(\s+only)?$|^no,?\s*thanks$|^continue without (accepting|agreeing)(\s+cookies)?$/i;
    // "Accept", "Accept all", "Allow all", "I agree", "Got it", …
    const ACCEPT_RE = /^(accept|allow|agree|i agree|got it|ok|okay)\b/i;

    const MIN_REMAINING = 400;  // chars of other page text that must survive
    const MAX_CLICKS = 3;       // reject clicks per document, ever
    const MAX_BANNER = 3000;    // chars; a cookie banner is short, a feed is not
    let clicks = 0;
    const clickedControls = new WeakSet();

    function injectCSS() {
        if (document.getElementById('tb-consent-css')) return;
        const root = document.head || document.documentElement;
        if (!root) return;
        const s = document.createElement('style');
        s.id = 'tb-consent-css';
        s.textContent = CSS;
        root.appendChild(s);
    }

    function hasPhrase(text) {
        if (!text) return false;
        const t = text.toLowerCase();
        for (let i = 0; i < PHRASES.length; i++) {
            if (t.indexOf(PHRASES[i]) !== -1) return true;
        }
        return false;
    }

    function labelOf(el) {
        const raw = el.getAttribute('aria-label') || el.value || el.textContent || '';
        const txt = raw.replace(/\s+/g, ' ').trim();
        // A consent button label is short. Anything longer is body copy that
        // happens to sit inside a clickable wrapper.
        return txt.length > 60 ? '' : txt;
    }

    // Find the reject control and whether an accept control exists. The pair is
    // what identifies a consent prompt: a lone "Decline" is a social action.
    function classify(root) {
        let reject = null;
        let accept = false;
        const controls = root.querySelectorAll(
            'button, a[role="button"], [role="button"], input[type="button"], input[type="submit"]'
        );
        for (let i = 0; i < controls.length; i++) {
            const label = labelOf(controls[i]);
            if (!label) continue;
            if (!reject && REJECT_RE.test(label)) reject = controls[i];
            if (!accept && ACCEPT_RE.test(label)) accept = true;
        }
        return { reject: reject, accept: accept };
    }

    // Elements whose own text carries consent copy. One text-node pass, same
    // shape as the LinkedIn blocker's TreeWalker.
    function phraseHosts() {
        const hosts = [];
        if (!document.body) return hosts;
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, null);
        let node;
        while (node = walker.nextNode()) {
            const raw = node.textContent;
            if (!raw || raw.length < 8 || raw.length > 600) continue;
            if (hasPhrase(raw) && node.parentElement) hosts.push(node.parentElement);
        }
        return hosts;
    }

    // Climb from the consent text to the smallest ancestor that also holds the
    // buttons, then through pure wrappers/backdrops that add no text of their
    // own. The text-growth check is what stops the climb at the banner instead
    // of swallowing the page (the failure mode a bare :has-text filter has).
    function containerFor(host) {
        let el = host;
        let best = null;
        for (let i = 0; i < 12 && el && el !== document.body; i++) {
            if ((el.textContent || '').length > MAX_BANNER) return null;
            // A place to write in means a chat or a post, not a banner.
            if (el.querySelector('textarea, [contenteditable="true"], [role="textbox"]')) return null;
            const c = classify(el);
            if (c.reject || c.accept) { best = el; break; }
            el = el.parentElement;
        }
        if (!best) return null;
        const baseLen = (best.textContent || '').length;
        let up = best.parentElement;
        for (let i = 0; i < 4 && up && up !== document.body && up !== document.documentElement; i++) {
            if ((up.textContent || '').length > baseLen * 1.15 + 30) break;
            best = up;
            up = up.parentElement;
        }
        return best;
    }

    function safeToHide(el) {
        if (!el || el === document.body || el === document.documentElement) return false;
        if (el.querySelector('input[type="password"]')) return false;
        const total = (document.body.textContent || '').length;
        const mine = (el.textContent || '').length;
        // A consent screen that IS the page (Google's "Before you continue")
        // must be left alone — hiding it produces an empty tab, not a clean one.
        if (total - mine < MIN_REMAINING) return false;
        return true;
    }

    function looksModal(el) {
        if (el.getAttribute('aria-modal') === 'true') return true;
        const role = el.getAttribute('role');
        if (role === 'dialog' || role === 'alertdialog') return true;
        try {
            const cs = getComputedStyle(el);
            return cs.position === 'fixed' && el.offsetHeight >= window.innerHeight * 0.8;
        } catch (e) {
            return false;
        }
    }

    // Only called for a container that actually looked modal, so a service that
    // legitimately runs an overflow:hidden shell (WhatsApp) is never touched
    // unless a full-viewport consent dialog was just removed from it.
    function unlockScroll() {
        [document.documentElement, document.body].forEach(function(n) {
            if (!n) return;
            try {
                if (getComputedStyle(n).overflow === 'hidden') {
                    n.style.setProperty('overflow', 'auto', 'important');
                }
            } catch (e) {}
        });
    }

    let actions = 0;  // banners hidden + reject clicks, ever

    function tryReject(btn) {
        if (!btn || clicks >= MAX_CLICKS || clickedControls.has(btn)) return;
        clickedControls.add(btn);
        clicks++;
        actions++;
        try {
            btn.click();
            console.log('[Tabburrito] consent: declined non-essential cookies via "' + labelOf(btn) + '"');
        } catch (e) {}
    }

    function handle(el) {
        if (!el || el.getAttribute('data-tb-consent') === 'hidden') return;
        if (el.closest('[data-tb-consent="hidden"]')) return;
        const c = classify(el);
        if (!c.reject && !c.accept) return;
        if (!safeToHide(el)) return;
        // Clicking is gated on the accept/reject PAIR — never on a lone reject.
        if (c.reject && c.accept) tryReject(c.reject);
        const modal = looksModal(el);
        el.setAttribute('data-tb-consent', 'hidden');
        actions++;
        if (modal) unlockScroll();
    }

    function sweep() {
        injectCSS();
        // Known CMP roots are hidden by the CSS above, which never runs
        // unlockScroll() — so a CMP that scroll-locked the page would leave it
        // locked with the banner invisible (Codex, 2026-08-12). Presence of a
        // CMP root is itself the evidence that the lock came from consent UI.
        const cmp = document.querySelectorAll(CMP_SELECTOR);
        if (cmp.length) {
            unlockScroll();
            cmp.forEach(function(el) {
                const c = classify(el);
                if (c.reject && c.accept) tryReject(c.reject);
            });
        }
        const hosts = phraseHosts();
        for (let i = 0; i < hosts.length; i++) {
            handle(containerFor(hosts[i]));
        }
    }

    // Cadence. A sweep is a full text-node walk, so on a live feed (which
    // mutates continuously) an unthrottled observer would re-walk the document
    // several times a second. Mutation-driven sweeps are coalesced to one per
    // MIN_GAP, and both paths back off once the page has been quiet — reset by
    // any action or by an SPA navigation, which is when banners reappear.
    const MIN_GAP = 2000;
    const QUIET_GAP = 15000;
    let timer = null;
    let lastSweep = 0;
    let quietRounds = 0;
    let lastUrl = location.href;

    function gap() {
        return quietRounds >= 3 ? QUIET_GAP : MIN_GAP;
    }

    function runSweep() {
        const before = actions;
        lastSweep = Date.now();
        try { sweep(); } catch (e) {}
        if (location.href !== lastUrl) {
            lastUrl = location.href;
            quietRounds = 0;
        } else {
            quietRounds = (actions === before) ? quietRounds + 1 : 0;
        }
    }

    function schedule() {
        if (timer) return;
        const wait = Math.max(250, gap() - (Date.now() - lastSweep));
        timer = setTimeout(function() {
            timer = null;
            runSweep();
        }, wait);
    }

    function heartbeat() {
        runSweep();
        setTimeout(heartbeat, quietRounds >= 3 ? QUIET_GAP : 5000);
    }

    function start() {
        if (!document.body) { setTimeout(start, 50); return; }
        new MutationObserver(schedule).observe(document.body, { childList: true, subtree: true });
        runSweep();
        // Safety net for banners injected without a body mutation we observed.
        setTimeout(heartbeat, 5000);
    }
    injectCSS();
    start();

    console.log('[Tabburrito] consent-banner blocker active');
})();
"#;

// Clipboard paste helpers, injected into services whose composers need them.
//
// Two features share one paste listener:
//
// 1. IMAGE PASTE. LinkedIn's composer has no `paste` handler for image blobs
//    (unlike X and Bluesky), so a screenshot must be saved to disk and
//    re-selected through the file picker. This takes the image off the
//    clipboard, wraps it in a File, and hands it to the site's OWN hidden
//    <input type="file"> via a synthetic DataTransfer. That is the same code
//    path the file picker drives, so previews, cropping, and alt-text behave
//    normally — we are not reimplementing the uploader, just feeding it.
//
//    The known Chrome extension for this (PEZ/linkedin-paste-image) requires
//    the user to open the image dialog and dismiss it first, because the file
//    input is not mounted until the media flow opens. We click the composer's
//    image button ourselves and wait for the input, so a plain Ctrl+V works.
//
// 2. PLAIN-TEXT PASTE (Ctrl+Shift+V). Pasting from Word/Docs/a web page drags
//    fonts, colours and link markup into the composer. Ctrl+Shift+V inserts
//    the clipboard's text/plain instead. Browsers do not route Ctrl+Shift+V to
//    the page at all (it is a browser-level shortcut), so the flag is armed on
//    keydown and consumed by the paste that immediately follows.
//
// DOM-volatility policy matches LINKEDIN_ADBLOCK_JS: match on semantic
// anchors (aria-label, accept, contenteditable) and never on hashed classes.
/// Services that get the paste helpers. Calendar is excluded: its composer is
/// a plain event form with no media attach flow.
const PASTE_HELPER_SERVICES: &[&str] = &["linkedin", "whatsapp", "messenger", "bluesky"];

/// Services whose composer ALREADY accepts a pasted image. These get the
/// plain-text paste only — intercepting their image paste would attach the
/// file twice. WhatsApp Web's native support verified 2026-08-05; Bluesky
/// handles image paste natively like X.
const NATIVE_IMAGE_PASTE_SERVICES: &[&str] = &["whatsapp", "bluesky"];

const PASTE_HELPERS_JS: &str = r#"
(function() {
    'use strict';
    if (window.__tbPasteImageBootstrapped) return;
    window.__tbPasteImageBootstrapped = true;

    var OPEN_MEDIA_SELECTORS = [
        'button[aria-label*="add media" i]',
        'button[aria-label*="add a photo" i]',
        'button[aria-label*="add photo" i]',
        'button[aria-label*="attach" i]',
        'button[aria-label*="photos & videos" i]',
        'button[aria-label*="photo" i]',
        'button[aria-label*="image" i]',
        'span[data-icon="plus-rounded"]',
        'span[data-icon="attach-menu-plus"]',
        'span[data-icon="clip"]'
    ];

    function isVisible(el) {
        if (!el) return false;
        var r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0;
    }

    // The composer dialog, when open, is the correct scope. Falling back to
    // the whole document would risk grabbing an unrelated image input
    // (e.g. the profile-photo uploader) and posting into the wrong place.
    function composerScope() {
        var dialog = document.querySelector('div[role="dialog"]');
        if (dialog && isVisible(dialog)) return dialog;
        var editor = document.querySelector('div[role="textbox"][contenteditable="true"]');
        if (editor) {
            var box = editor.closest('form') || editor.parentElement;
            for (var i = 0; box && i < 6; i++) {
                if (box.querySelector('input[type="file"]')) return box;
                box = box.parentElement;
            }
        }
        return document;
    }

    function findImageInput(scope) {
        var inputs = (scope || document).querySelectorAll('input[type="file"]');
        for (var i = 0; i < inputs.length; i++) {
            var accept = inputs[i].accept || '';
            // accept="image/*" or an explicit list containing an image type.
            if (/image/i.test(accept)) return inputs[i];
        }
        return null;
    }

    function clickOpenMedia(scope) {
        var root = (scope && scope !== document) ? scope : document;
        for (var s = 0; s < OPEN_MEDIA_SELECTORS.length; s++) {
            var btns = root.querySelectorAll(OPEN_MEDIA_SELECTORS[s]);
            for (var i = 0; i < btns.length; i++) {
                if (isVisible(btns[i])) { btns[i].click(); return true; }
            }
        }
        return false;
    }

    // Wait for LinkedIn to mount the file input after we open the media flow.
    function waitForInput(timeoutMs) {
        return new Promise(function(resolve) {
            var found = findImageInput(composerScope());
            if (found) { resolve(found); return; }
            var done = false;
            var obs = new MutationObserver(function() {
                var el = findImageInput(composerScope());
                if (el && !done) { done = true; obs.disconnect(); resolve(el); }
            });
            obs.observe(document.documentElement, { childList: true, subtree: true });
            setTimeout(function() {
                if (done) return;
                done = true;
                obs.disconnect();
                resolve(findImageInput(composerScope()));
            }, timeoutMs);
        });
    }

    // Screenshot clipboards commonly carry text/html at index 0 with the
    // image later, so scan every item rather than trusting items[0].
    function imageItemFrom(clipboardData) {
        if (!clipboardData) return null;
        var items = clipboardData.items;
        if (!items) return null;
        for (var i = 0; i < items.length; i++) {
            if (items[i] && items[i].kind === 'file' && /^image\//i.test(items[i].type || '')) {
                return items[i];
            }
        }
        return null;
    }

    // A screen capture (ShareX, Snipping Tool, PrtScn) puts real bitmap DATA
    // on the clipboard, so imageItemFrom finds a file. "Copy image" in a
    // browser does NOT: it copies an HTML fragment referencing the image by
    // URL, so there is no file to attach and a naive handler silently does
    // nothing. Recover the URL so copying an image from Bluesky/X/anywhere
    // works the same as a screenshot.
    function imageUrlFromClipboard(clipboardData) {
        if (!clipboardData || !clipboardData.getData) return null;

        var html = '';
        try { html = clipboardData.getData('text/html') || ''; } catch (e) {}
        if (html) {
            // Prefer srcset's first candidate? No — src is the canonical
            // single image; srcset entries can be tiny thumbnails.
            var m = html.match(/<img[^>]+src\s*=\s*["']([^"']+)["']/i);
            if (m && m[1]) return decodeHtmlEntities(m[1]);
        }

        var text = '';
        try { text = (clipboardData.getData('text/plain') || '').trim(); } catch (e) {}
        // A bare image URL, or a data: URI copied as text.
        if (/^data:image\//i.test(text)) return text;
        if (/^https?:\/\//i.test(text) && !/\s/.test(text)) return text;

        return null;
    }

    function decodeHtmlEntities(s) {
        var el = document.createElement('textarea');
        el.innerHTML = s;
        return el.value;
    }

    // Fetch a referenced image and turn it into a File.
    //
    // Runs in the page's own context, so it carries the page's credentials
    // and origin — a CDN that allows the site's own images will serve these.
    // Anything that fails (hotlink protection, CORS, an HTML error page) is
    // reported rather than silently attaching garbage.
    function fileFromUrl(url) {
        return fetch(url, { credentials: 'omit', mode: 'cors' })
            .catch(function() {
                // no-cors gives an opaque response we cannot read, so a
                // second attempt would not help; surface the original error.
                return Promise.reject(new Error('fetch blocked'));
            })
            .then(function(res) {
                if (!res || !res.ok) throw new Error('HTTP ' + (res && res.status));
                return res.blob();
            })
            .then(function(blob) {
                if (!blob || !/^image\//i.test(blob.type || '')) {
                    throw new Error('not an image (' + (blob && blob.type) + ')');
                }
                return new File(
                    [blob],
                    'pasted-image.' + extensionFor(blob.type),
                    { type: blob.type }
                );
            });
    }

    function extensionFor(mime) {
        if (/png/i.test(mime)) return 'png';
        if (/jpe?g/i.test(mime)) return 'jpg';
        if (/gif/i.test(mime)) return 'gif';
        if (/webp/i.test(mime)) return 'webp';
        return 'png';
    }

    // WhatsApp and Messenger use contenteditable composers too, but not
    // always inside a form/dialog, so accept a bare editable element as well.
    function inComposer(target) {
        if (!target || !target.closest) return false;
        if (target.closest('div[role="textbox"][contenteditable="true"], div[role="dialog"], form')) {
            return true;
        }
        var editable = target.closest('[contenteditable="true"]');
        if (editable) return true;
        // A plain <textarea> composer (some Messenger surfaces).
        return !!(target.tagName === 'TEXTAREA');
    }

    // --- Plain-text paste (Ctrl+Shift+V) ----------------------------------
    // Ctrl+Shift+V never reaches the page as a paste event (the browser owns
    // that chord and pastes rich content), so arm a flag on keydown and let
    // the paste handler below consume it.
    var plainTextArmed = false;
    document.addEventListener('keydown', function(e) {
        if ((e.ctrlKey || e.metaKey) && e.shiftKey && (e.key === 'V' || e.key === 'v')) {
            plainTextArmed = true;
            // The flag must not survive to some later, unrelated paste.
            setTimeout(function() { plainTextArmed = false; }, 1000);
        }
    }, true);

    function insertPlainText(text) {
        if (!text) return false;
        // execCommand is deprecated but remains the only reliable way to
        // insert into a contenteditable while preserving the site's own
        // undo stack and input events. document.execCommand('insertText')
        // fires beforeinput/input, which React composers listen for.
        try {
            return document.execCommand('insertText', false, text);
        } catch (err) {
            return false;
        }
    }

    document.addEventListener('paste', function(event) {
        // Plain-text paste takes priority: the user explicitly asked to strip
        // formatting, so do not divert into the image path.
        if (plainTextArmed) {
            plainTextArmed = false;
            if (inComposer(event.target) && event.clipboardData) {
                var text = event.clipboardData.getData('text/plain');
                if (text && insertPlainText(text)) {
                    event.preventDefault();
                    event.stopPropagation();
                    return;
                }
            }
        }

        // Only hijack pastes aimed at a composer/comment box, so pasting an
        // image into search or an unrelated field is left alone.
        if (!inComposer(event.target)) return;

        // Sites that already accept pasted images (WhatsApp, Bluesky) handle
        // this themselves; intercepting would double-attach. Only step in
        // where the site has no image paste of its own.
        if (window.__tbPasteImageNative) return;

        // Two clipboard shapes reach us:
        //  - a screen capture (ShareX, PrtScn) carries real bitmap DATA;
        //  - "Copy image" in a browser carries only an HTML <img> REFERENCE,
        //    which is why copying from Bluesky previously did nothing.
        var item = imageItemFrom(event.clipboardData);
        var url = item ? null : imageUrlFromClipboard(event.clipboardData);
        if (!item && !url) return;

        // We are handling it — stop the site inserting a stray text node.
        event.preventDefault();
        event.stopPropagation();

        var filePromise;
        if (item) {
            var f = item.getAsFile();
            if (!f) return;
            var type = f.type || 'image/png';
            filePromise = Promise.resolve(new File(
                [f],
                'pasted-image.' + extensionFor(type),
                { type: type, lastModified: f.lastModified || 0 }
            ));
        } else {
            filePromise = fileFromUrl(url);
        }

        var scope = composerScope();
        var input = findImageInput(scope);
        var ready = input ? Promise.resolve(input) : (clickOpenMedia(scope), waitForInput(4000));

        Promise.all([ready, filePromise]).then(function(pair) {
            var fileInput = pair[0];
            var named = pair[1];
            if (!fileInput) {
                console.warn('[Tabburrito] paste-image: no image file input found');
                return;
            }

            // LinkedIn posts accept MULTIPLE images. Assigning a fresh
            // DataTransfer would drop whatever is already attached, so carry
            // the existing selection over and append. Only do this when the
            // input actually allows multiple files.
            var dt = new DataTransfer();
            var existing = fileInput.files;
            if (fileInput.multiple && existing && existing.length) {
                for (var i = 0; i < existing.length; i++) dt.items.add(existing[i]);
                // Give each addition a distinct name so the site does not
                // dedupe them as the same upload.
                named = new File([named], 'pasted-image-' + (existing.length + 1) +
                    '.' + extensionFor(named.type), { type: named.type });
            }
            dt.items.add(named);
            fileInput.files = dt.files;
            // React/Ember listeners need a bubbling event; a bare
            // new Event('change') does not reach delegated handlers.
            fileInput.dispatchEvent(new Event('input', { bubbles: true }));
            fileInput.dispatchEvent(new Event('change', { bubbles: true }));
        }).catch(function(err) {
            console.warn('[Tabburrito] paste-image failed:', err && err.message ? err.message : err);
        });
    }, true);

    console.log('[Tabburrito] paste helpers active');
})();
"#;

// Non-English post hider — LinkedIn, Bluesky, X. Injected at document start
// in the top frame; inert until the shell turns it on with
// window.__tbSetHideForeign(true). Detection reuses each site's OWN language
// signal, so it is free, instant and needs no model:
//   LinkedIn: a post's text box sits inside a "translatable-commentary-…"
//             wrapper only when LinkedIn offers "Show translation" (verified
//             2026-11-04: 4/4 foreign posts flagged, 0/32 English posts).
//   Bluesky:  every post record carries the author's declared `langs`; read
//             from the feed API responses as they arrive (fetch wrapper).
//             Posts with no declared language are left alone.
//   X:        tweet text carries a `lang` attribute set by X itself.
const FOREIGN_FILTER_JS: &str = r#"
(function() {
    'use strict';
    if (window.top !== window || window.__tbForeignBoot) return;
    window.__tbForeignBoot = true;
    const host = location.hostname;
    const ATTR = 'data-tb-lang-hidden';
    let enabled = false;

    // --- Bluesky: learn each post's declared languages from API traffic.
    const bskyLangs = new Map(); // rkey -> [langs]
    if (host.endsWith('bsky.app')) {
        const orig = window.fetch;
        window.fetch = async function(input) {
            const res = await orig.apply(this, arguments);
            try {
                const u = String((input && (input.url || input.href)) || input || '');
                if (u.indexOf('/xrpc/app.bsky.') !== -1) {
                    res.clone().json().then((j) => {
                        const walk = (o, depth) => {
                            if (!o || typeof o !== 'object' || depth > 12) return;
                            if (o.uri && o.record && o.record.$type === 'app.bsky.feed.post') {
                                bskyLangs.set(String(o.uri).split('/').pop(), o.record.langs || []);
                            }
                            for (const k in o) walk(o[k], depth + 1);
                        };
                        walk(j, 0);
                        if (enabled) schedule();
                    }).catch(() => {});
                }
            } catch (_) {}
            return res;
        };
    }

    function isEnglishTag(tag) { return /^en(-|$)/i.test(tag || ''); }

    // Returns [containerToHide, isForeign] pairs for the current page.
    function candidates() {
        const out = [];
        if (host.endsWith('linkedin.com')) {
            document.querySelectorAll('[role="listitem"][componentkey*="FeedType"]').forEach((post) => {
                // Hidden only when EVERY text block is one LinkedIn offers to
                // translate: a reshare with an English layer (either the
                // resharer's note or the original) stays visible.
                const boxes = post.querySelectorAll('[data-testid="expandable-text-box"]');
                if (!boxes.length) return; // not rendered yet / no text: decide later
                let foreign = true;
                for (const b of boxes) {
                    if (!b.closest('[id^="translatable-commentary-"]')) { foreign = false; break; }
                }
                out.push([post, foreign]);
            });
        } else if (host.endsWith('bsky.app')) {
            document.querySelectorAll('[data-testid^="feedItem-by-"]').forEach((item) => {
                const a = item.querySelector('a[href*="/post/"]');
                if (!a) return;
                const rkey = (a.getAttribute('href').split('/post/')[1] || '').split(/[/?#]/)[0];
                const langs = bskyLangs.get(rkey);
                if (!langs) return; // unknown yet
                out.push([item, langs.length > 0 && !langs.some(isEnglishTag)]);
            });
        } else if (host === 'x.com' || host.endsWith('.x.com') || host.endsWith('twitter.com')) {
            document.querySelectorAll('article[data-testid="tweet"]').forEach((art) => {
                const t = art.querySelector('[data-testid="tweetText"][lang]');
                if (!t) return;
                const lang = (t.getAttribute('lang') || '').toLowerCase();
                // und = undetermined, zxx = no text, q** = X's media/mention/hashtag-only codes
                const foreign = /^[a-z]{2,3}(-|$)/.test(lang) && !isEnglishTag(lang) &&
                    lang !== 'und' && lang !== 'zxx' && !/^q[a-z]{2}$/.test(lang);
                out.push([art.closest('[data-testid="cellInnerDiv"]') || art, foreign]);
            });
        }
        return out;
    }

    function scan() {
        if (!enabled) return;
        for (const [el, foreign] of candidates()) {
            if (foreign) el.setAttribute(ATTR, '1');
            else if (el.getAttribute(ATTR) === '1') el.removeAttribute(ATTR);
        }
    }
    function showAll() {
        document.querySelectorAll('[' + ATTR + '="1"]').forEach((el) => el.removeAttribute(ATTR));
    }

    let timer = null;
    function schedule() {
        if (timer) return;
        timer = setTimeout(() => { timer = null; scan(); }, 250);
    }

    function injectCss() {
        if (document.getElementById('tb-lang-css')) return;
        const s = document.createElement('style');
        s.id = 'tb-lang-css';
        s.textContent = '[' + ATTR + '="1"]{display:none !important;}';
        (document.head || document.documentElement).appendChild(s);
    }

    const obs = new MutationObserver(() => { if (enabled) schedule(); });
    function start() {
        if (!document.body) { setTimeout(start, 50); return; }
        injectCss();
        obs.observe(document.body, { childList: true, subtree: true });
        scan();
    }
    start();

    window.__tbSetHideForeign = function(on) {
        enabled = !!on;
        if (enabled) scan(); else showAll();
    };
})();
"#;

// X (Twitter) cleanup — the X equivalent of the LinkedIn blocker, approximating
// what uBlock Origin's filter lists remove. Anchored only on X's semantic
// data-testid / aria attributes and on the visible "Ad" label, never on its
// generated class names. Blast radius is one timeline cell per match.
const X_CLEANUP_JS: &str = r#"
(function() {
    'use strict';
    if (window.top !== window || window.__tbXBoot) return;
    window.__tbXBoot = true;

    const CSS = `
        [data-tb-x-hidden="1"] { display: none !important; }
        /* Right column: trends, who-to-follow, Premium, live, news. Search stays. */
        [data-testid="sidebarColumn"] section,
        [data-testid="sidebarColumn"] aside,
        [data-testid="sidebarColumn"] [aria-label="Footer"] { display: none !important; }
        /* Left nav and post menus: Grok, Premium, Verified Orgs, Jobs, Business */
        a[href="/i/grok"], a[href^="/i/grok?"], a[href="/i/premium_sign_up"],
        a[href="/i/verified-orgs-signup"], a[href="/jobs"], a[href^="/i/jobs"],
        a[href="/i/premium_business_sign_up"],
        [data-testid="premium-signup-tab"], [data-testid="verified_orgs-signup-tab"],
        [data-testid="GrokDrawer"], button[aria-label="Grok actions"] { display: none !important; }
    `;
    function injectCss() {
        if (document.getElementById('tb-x-css')) return;
        const s = document.createElement('style');
        s.id = 'tb-x-css';
        s.textContent = CSS;
        (document.head || document.documentElement).appendChild(s);
    }

    const AD_LABELS = new Set(['ad', 'promoted']);
    const MODULE_HEADINGS = /^(who to follow|you might like|relevant people|topics to follow|discover more|creators for you|subscribe to premium|trending now|today's news|what's happening|live on x)$/i;

    function hideCell(el) {
        const cell = el && el.closest && el.closest('[data-testid="cellInnerDiv"]');
        if (cell) cell.setAttribute('data-tb-x-hidden', '1');
    }

    function scan() {
        // 1. Promoted posts: the placementTracking wrapper, or an "Ad" label
        //    as a short leaf span in the tweet (never body text: tweet text
        //    lives inside [data-testid="tweetText"], which is skipped).
        document.querySelectorAll('[data-testid="placementTracking"]').forEach(hideCell);
        document.querySelectorAll('article[data-testid="tweet"]').forEach((art) => {
            const spans = art.querySelectorAll('span');
            for (const sp of spans) {
                if (sp.children.length || sp.closest('[data-testid="tweetText"]')) continue;
                const t = (sp.textContent || '').trim().toLowerCase();
                if (AD_LABELS.has(t)) { hideCell(art); return; }
            }
        });
        // 2. Timeline modules ("Who to follow" etc.): hide the heading cell
        //    and the following non-tweet cells up to the next real post.
        document.querySelectorAll('[data-testid="cellInnerDiv"] h2').forEach((h) => {
            if (!MODULE_HEADINGS.test((h.textContent || '').trim())) return;
            const cell = h.closest('[data-testid="cellInnerDiv"]');
            if (!cell) return;
            cell.setAttribute('data-tb-x-hidden', '1');
            let next = cell.nextElementSibling;
            for (let i = 0; next && i < 12; i++, next = next.nextElementSibling) {
                if (next.querySelector('article[data-testid="tweet"]')) break;
                next.setAttribute('data-tb-x-hidden', '1');
            }
        });
    }

    // Home: open the chronological "Following" tab once per page load, so
    // the algorithmic "For you" mix is not the default. A later manual click
    // on "For you" is respected.
    let followingDone = false;
    function preferFollowing() {
        if (followingDone || location.pathname !== '/home') return;
        const tabs = [...document.querySelectorAll('[role="tablist"] [role="tab"]')];
        const following = tabs.find((t) => (t.textContent || '').trim() === 'Following');
        if (!following) return;
        followingDone = true;
        if (following.getAttribute('aria-selected') !== 'true') following.click();
    }

    let timer = null;
    const obs = new MutationObserver(() => {
        if (timer) return;
        timer = setTimeout(() => { timer = null; scan(); preferFollowing(); }, 250);
    });
    function start() {
        if (!document.body) { setTimeout(start, 50); return; }
        injectCss();
        obs.observe(document.body, { childList: true, subtree: true });
        scan();
        preferFollowing();
    }
    start();
    console.log('[Tabburrito] X cleanup active');
})();
"#;

// AI-feature hider — removes AI entry points from the main UI without
// touching anything else. Only selectors verified on the live sites are
// listed; an unverified guess would hide nothing at best and a real control
// at worst. (2026-11-04: WhatsApp's left-rail "Meta AI" button. Messenger,
// Calendar and the LinkedIn feed showed no AI entry point at that time; X's
// Grok entries are handled in X_CLEANUP_JS.)
const AI_HIDE_CSS: &[(&str, &str)] = &[(
    "whatsapp",
    r#"button[aria-label="Meta AI"]{display:none !important;}"#,
)];

fn ai_hide_js(service_id: &str) -> Option<String> {
    let css = AI_HIDE_CSS.iter().find(|(id, _)| *id == service_id)?.1;
    Some(format!(
        r#"(function(){{if(window.top!==window)return;function go(){{if(!document.documentElement){{setTimeout(go,50);return;}}if(document.getElementById('tb-ai-css'))return;var s=document.createElement('style');s.id='tb-ai-css';s.textContent={css:?};(document.head||document.documentElement).appendChild(s);}}go();}})();"#
    ))
}

// LinkedIn feed Top/Recent enforcer — semantic text only, no hashed classes.
const LINKEDIN_FEED_SORT_JS: &str = r#"
(function() {
    'use strict';
    if (window.__tbFeedSortBootstrapped) {
        if (typeof window.__tbApplyLinkedInSort === 'function') {
            window.__tbApplyLinkedInSort(window.__tbLinkedInSort || 'recent');
        }
        return;
    }
    window.__tbFeedSortBootstrapped = true;
    if (!window.__tbLinkedInSort) window.__tbLinkedInSort = 'recent';

    function want() {
        return (window.__tbLinkedInSort === 'top') ? 'top' : 'recent';
    }
    function wantLabel() {
        return want() === 'recent' ? 'Recent' : 'Top';
    }

    function norm(s) {
        return (s || '').replace(/\s+/g, ' ').trim();
    }
    function lower(s) { return norm(s).toLowerCase(); }

    function visible(el) {
        if (!el || !el.getBoundingClientRect) return false;
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0;
    }

    function clickEl(el) {
        if (!el) return false;
        try {
            el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, view: window }));
            return true;
        } catch (_) {
            try { el.click(); return true; } catch (e) { return false; }
        }
    }

    // 2026-11 layout: the control is a [role=button] reading
    // "Select feed view: Most recent first" and opens [role=menuitem]s
    // "Most recent first" / "Most relevant first". Older layouts used
    // "Sort by: Top/Recent". Both are matched on visible text only.
    function classify(t) {
        if (!t) return null;
        if (t.includes('most recent') || t === 'recent' || t.endsWith(': recent')) return 'recent';
        if (t.includes('most relevant') || t === 'top' || t.endsWith(': top') || t.includes('top post')) return 'top';
        return null;
    }

    function findSortTrigger() {
        const nodes = document.querySelectorAll('button, [role="button"], [aria-haspopup="menu"]');
        let best = null;
        for (const el of nodes) {
            if (!visible(el)) continue;
            const t = lower(el.textContent || el.getAttribute('aria-label') || '');
            if (!t || t.length > 80) continue;
            if (t.startsWith('select feed view') || t.includes('sort by')) return el;
            if (t === 'top' || t === 'recent') {
                const nearby = lower((el.parentElement && el.parentElement.textContent) || '');
                if (nearby.includes('sort')) best = best || el;
            }
        }
        return best;
    }

    function currentSort() {
        const trigger = findSortTrigger();
        if (trigger) {
            const t = lower(trigger.textContent || trigger.getAttribute('aria-label') || '');
            const c = classify(t.replace(/^.*?(select feed view|sort by)\s*:?\s*/, ''));
            if (c) return c;
        }
        // Fallback: the feed items carry the feed type in their componentkey.
        const item = document.querySelector('[role="listitem"][componentkey*="FeedType_MAIN_FEED_"]');
        if (item) {
            const k = item.getAttribute('componentkey') || '';
            if (k.endsWith('MAIN_FEED_RECENT')) return 'recent';
            if (k.endsWith('MAIN_FEED_RELEVANCE')) return 'top';
        }
        return null;
    }

    function findMenuOption(target) {
        const nodes = document.querySelectorAll('[role="menuitem"], [role="menuitemradio"], [role="option"]');
        for (const el of nodes) {
            if (!visible(el)) continue;
            const t = lower(el.textContent || el.getAttribute('aria-label') || '');
            if (!t || t.length > 40) continue;
            if (classify(t) === target) return el;
        }
        return null;
    }

    let applying = false;
    // Never flap the menu: at most 3 attempts per minute, so a layout we
    // cannot read leaves the page alone instead of opening the menu forever.
    let attempts = [];
    function apply() {
        if (applying) return;
        if (!location.pathname.includes('/feed')) return;
        const target = want();
        const cur = currentSort();
        if (cur === target) return;
        const now = Date.now();
        attempts = attempts.filter(t => now - t < 60000);
        if (attempts.length >= 3) return;
        const trigger = findSortTrigger();
        if (!trigger) return;
        attempts.push(now);
        applying = true;
        try {
            if (!findMenuOption(target)) clickEl(trigger);
            let waited = 0;
            const poll = () => {
                const opt = findMenuOption(target);
                if (opt) { clickEl(opt); applying = false; return; }
                waited += 150;
                if (waited >= 2000) {
                    // Option never appeared: close the menu we opened.
                    if (trigger.getAttribute('aria-expanded') === 'true') clickEl(trigger);
                    applying = false;
                    return;
                }
                setTimeout(poll, 150);
            };
            setTimeout(poll, 150);
        } catch (_) {
            applying = false;
        }
    }

    window.__tbApplyLinkedInSort = function(sort) {
        window.__tbLinkedInSort = (sort === 'top') ? 'top' : 'recent';
        attempts = [];
        apply();
    };

    setTimeout(apply, 800);
    setTimeout(apply, 2000);
    setTimeout(apply, 5000);
    setInterval(() => {
        const cur = currentSort();
        if (cur && cur !== want()) apply();
    }, 4000);

    const obs = new MutationObserver(() => {
        if (window.__tbSortObsTimer) return;
        window.__tbSortObsTimer = setTimeout(() => {
            window.__tbSortObsTimer = null;
            apply();
        }, 600);
    });
    try {
        obs.observe(document.documentElement, { childList: true, subtree: true });
    } catch (_) {}

    console.log('[Tabburrito] LinkedIn feed sort → ' + wantLabel());
})();
"#;

// WhatsApp / Messenger 1:1 DM unread reporter — encodes count into document.title.
const UNREAD_BOOTSTRAP_JS: &str = r#"
(function() {
    'use strict';
    if (window.__tbUnreadBootstrapped) return;
    window.__tbUnreadBootstrapped = true;
    const MARK = '\u2063';
    const host = location.hostname || '';

    function report(n) {
        n = Math.max(0, Math.floor(Number(n) || 0));
        // WhatsApp rewrites document.title on its own (e.g. back to plain
        // "WhatsApp"), which erases the marker. Re-stamp whenever it is
        // missing, not only when the count changes.
        const stamped = String(document.title || '').indexOf(MARK + 'TB' + n + MARK) !== -1;
        if (window.__tbLastUnread === n && stamped) return;
        window.__tbLastUnread = n;
        try {
            const cleaned = String(document.title || '').replace(new RegExp(MARK + 'TB\\d+' + MARK, 'g'), '');
            document.title = cleaned + MARK + 'TB' + n + MARK;
        } catch (_) {}
    }

    function parseCount(text) {
        const m = String(text || '').match(/(\d+)/);
        return m ? parseInt(m[1], 10) : 0;
    }

    function isGroupish(el) {
        if (!el) return true;
        const hay = (
            (el.getAttribute('aria-label') || '') + ' ' +
            (el.getAttribute('title') || '') + ' ' +
            (el.textContent || '')
        ).toLowerCase();
        if (/\b(group|community|channel|broadcast|announcement|status)\b/.test(hay)) return true;
        if (el.querySelector('[data-testid="default-group"], [data-testid="group"], [data-icon="default-group"], [data-icon="community"], [data-testid="default-community"], [data-testid="newsletter-icon"], [data-testid="channel-icon"]')) {
            return true;
        }
        // Stacked/multi avatars often indicate groups
        const imgs = el.querySelectorAll('img');
        if (imgs.length >= 3) return true;
        return false;
    }

    function inArchivedEntry(el) {
        if (el.closest('[data-testid="chatlist-panel-archived-button"]')) return true;
        const row = el.closest('[data-testid="cell-frame-container"]');
        return !!(row && row.querySelector('[data-icon="ic-archive"], [data-icon="archived"]'));
    }

    function countWhatsApp() {
        let total = 0;
        const badges = document.querySelectorAll(
            'span[aria-label*="unread message" i], span[aria-label*="unread messages" i], [data-testid="icon-unread-count"], span[data-testid="icon-unread-count"]'
        );
        const seen = new Set();
        badges.forEach((badge) => {
            // The "Archived" entry at the top of the chat list carries its own
            // unread badge for archived chats; counting it showed "3" while
            // WhatsApp's Unread filter was empty (2026-11-04).
            if (inArchivedEntry(badge)) return;
            const row = badge.closest('[data-testid="cell-frame-container"]')
                || badge.closest('[role="listitem"]')
                || badge.closest('div[tabindex="-1"]')
                || badge.parentElement;
            if (!row || seen.has(row)) return;
            seen.add(row);
            if (isGroupish(row)) return;
            const label = badge.getAttribute('aria-label') || badge.textContent || '';
            const n = parseCount(label) || parseCount(badge.textContent) || 1;
            if (n > 0) total += n;
        });
        // Fallback: green unread pills inside chat list without aria-label
        if (total === 0) {
            document.querySelectorAll('#pane-side span').forEach((span) => {
                const t = (span.textContent || '').trim();
                if (!/^\d{1,3}$/.test(t)) return;
                if (inArchivedEntry(span)) return;
                const row = span.closest('[data-testid="cell-frame-container"]')
                    || span.closest('[role="listitem"]')
                    || span.closest('div[tabindex="-1"]');
                if (!row || isGroupish(row)) return;
                // Likely a timestamp if gray and not badge-like — require parent with unread styling heuristics
                const parentText = (span.parentElement && span.parentElement.getAttribute('aria-label')) || '';
                if (/unread/i.test(parentText) || /unread/i.test(span.getAttribute('aria-label') || '')) {
                    total += parseInt(t, 10);
                }
            });
        }
        return total;
    }

    function countMessenger() {
        let total = 0;
        const rows = document.querySelectorAll(
            '[role="row"], [role="listitem"], a[href*="/messages/"], a[href*="/t/"]'
        );
        const seen = new Set();
        rows.forEach((row) => {
            if (seen.has(row)) return;
            // Prefer the chat row container
            const container = row.closest('[role="row"]') || row;
            if (seen.has(container)) return;
            seen.add(container);
            if (isGroupish(container)) return;

            const aria = (container.getAttribute('aria-label') || '').toLowerCase();
            // Messenger often encodes unread in aria-label: "X unread items" / "unread"
            let n = 0;
            const m = aria.match(/(\d+)\s+unread/);
            if (m) n = parseInt(m[1], 10);
            else if (/\bunread\b/.test(aria)) n = 1;

            // Blue unread dot / badge
            if (n === 0) {
                const badge = container.querySelector(
                    '[aria-label*="unread" i], [data-visualcompletion="ignore"] span'
                );
                if (badge) {
                    const bt = (badge.getAttribute('aria-label') || badge.textContent || '').trim();
                    if (/unread/i.test(bt)) n = parseCount(bt) || 1;
                    else if (/^\d{1,3}$/.test(bt)) {
                        // numeric badge near bold title is a common unread pattern
                        const bold = container.querySelector('span[style*="font-weight"], strong, [class*="bold"]');
                        if (bold) n = parseInt(bt, 10);
                    }
                }
            }

            // Fail closed: if we can't confirm DM + unread, skip
            if (n > 0) total += n;
        });
        return total;
    }

    function tick() {
        try {
            let n = 0;
            if (host.includes('whatsapp')) n = countWhatsApp();
            else if (host.includes('messenger') || host.includes('facebook')) n = countMessenger();
            report(n);
        } catch (_) {}
    }

    window.__tbGetDmUnread = function() {
        if (host.includes('whatsapp')) return countWhatsApp();
        if (host.includes('messenger') || host.includes('facebook')) return countMessenger();
        return 0;
    };

    setTimeout(tick, 1500);
    setInterval(tick, 3000);
    const obs = new MutationObserver(() => {
        if (window.__tbUnreadObsTimer) return;
        window.__tbUnreadObsTimer = setTimeout(() => {
            window.__tbUnreadObsTimer = null;
            tick();
        }, 500);
    });
    try { obs.observe(document.documentElement, { childList: true, subtree: true, characterData: true }); } catch (_) {}
})();
"#;

fn external_link_bootstrap_js(internal_hosts: &[&str]) -> String {
    let hosts_list = internal_hosts
        .iter()
        .map(|host| format!("\"{host}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
(function() {{
    if (window.__tabburritoLinkHandler) return;
    window.__tabburritoLinkHandler = true;
    const ALLOWED = new Set([{hosts_list}]);
    function hostAllowed(hostname) {{
        if (!hostname) return false;
        for (const allowed of ALLOWED) {{
            if (hostname === allowed || hostname.endsWith('.' + allowed)) return true;
        }}
        return false;
    }}
    function __tbDebugLog(_hypothesisId, _location, _message, _data) {{}}
    // Route File System Access saves through a normal <a download> so WebView2
    // fires DownloadStarting (which Tabburrito turns into a Save As dialog).
    try {{
        if (!window.__tbSavePickerPatched) {{
            window.__tbSavePickerPatched = true;
            const hadNative = typeof window.showSaveFilePicker === 'function';
            __tbDebugLog('B', 'bootstrap.js:showSaveFilePicker', 'installing download polyfill', {{
                hadNative: hadNative
            }});
            window.showSaveFilePicker = async function(options) {{
                const suggested = (options && options.suggestedName) || 'download';
                __tbDebugLog('B', 'bootstrap.js:showSaveFilePicker', 'polyfill showSaveFilePicker called', {{
                    suggestedName: suggested
                }});
                let saved = new Blob([]);
                return {{
                    kind: 'file',
                    name: suggested,
                    async getFile() {{
                        return new File([saved], suggested);
                    }},
                    async createWritable(options) {{
                        // `parts` joined is the file so far, `size` its length,
                        // `pos` where the next write lands.
                        let parts = (options && options.keepExistingData) ? [saved] : [];
                        let size = parts.length ? saved.size : 0;
                        let pos = 0;
                        function resize(to) {{
                            if (to < size) parts = [new Blob(parts).slice(0, to)];
                            else if (to > size) parts.push(new Uint8Array(to - size));
                            size = to;
                        }}
                        function offset(value, name) {{
                            if (!Number.isInteger(value) || value < 0) {{
                                throw new TypeError(name + ' must be a whole number of bytes');
                            }}
                            return value;
                        }}
                        const stream = {{
                            async write(data) {{
                                if (data == null) return;
                                if (typeof data === 'object' && data.type === 'seek') return stream.seek(data.position);
                                if (typeof data === 'object' && data.type === 'truncate') return stream.truncate(data.size);
                                if (typeof data === 'object' && data.type === 'write') {{
                                    if (data.position != null) pos = offset(data.position, 'position');
                                    data = data.data;
                                }}
                                const piece = new Blob([data]);
                                if (pos > size) resize(pos);
                                if (pos === size) {{
                                    parts.push(piece);
                                }} else {{
                                    const all = new Blob(parts);
                                    parts = [all.slice(0, pos), piece, all.slice(pos + piece.size)];
                                }}
                                pos += piece.size;
                                size = Math.max(size, pos);
                            }},
                            async seek(position) {{ pos = offset(position, 'position'); }},
                            async truncate(to) {{
                                resize(offset(to, 'size'));
                                if (pos > size) pos = size;
                            }},
                            async abort() {{ parts = []; size = 0; pos = 0; }},
                            async close() {{
                                const blob = new Blob(parts);
                                saved = blob;
                                const objectUrl = URL.createObjectURL(blob);
                                const a = document.createElement('a');
                                a.href = objectUrl;
                                a.download = suggested;
                                a.style.display = 'none';
                                document.documentElement.appendChild(a);
                                a.click();
                                a.remove();
                                setTimeout(function() {{ URL.revokeObjectURL(objectUrl); }}, 60_000);
                                __tbDebugLog('B', 'bootstrap.js:showSaveFilePicker', 'polyfill triggered anchor download', {{
                                    suggestedName: suggested,
                                    size: blob.size
                                }});
                            }}
                        }};
                        return stream;
                    }}
                }};
            }};
        }}
    }} catch (err) {{
        __tbDebugLog('B', 'bootstrap.js:showSaveFilePicker', 'showSaveFilePicker polyfill failed', {{
            error: String(err && (err.message || err))
        }});
    }}
    // #endregion
    document.addEventListener('click', function(e) {{
        // #region agent log
        try {{
            const t = e.target && (e.target.closest('[aria-label],button,a,[role="button"]') || e.target);
            const label = (t && (t.getAttribute('aria-label') || t.getAttribute('title') || t.textContent || '') || '').trim().slice(0, 80);
            if (/download|save|descargar|guardar|baixar|enregistrer/i.test(label)) {{
                __tbDebugLog('D', 'bootstrap.js:click', 'download-ish click', {{
                    label: label,
                    tag: t && t.tagName,
                    href: t && t.href || null
                }});
            }}
        }} catch (_) {{}}
        // #endregion
        if (e.defaultPrevented || e.button !== 0) return;
        if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
        const el = e.target.closest('a[href], [role="link"][href]');
        if (!el || !el.href) return;
        let url;
        try {{
            url = new URL(el.href);
        }} catch {{
            return;
        }}
        if (url.protocol === 'javascript:') return;
        if (url.protocol !== 'http:' && url.protocol !== 'https:') return;
        if (url.hash && el.getAttribute('href')?.startsWith('#')) return;
        if (hostAllowed(url.hostname)) return;
        // #region agent log
        __tbDebugLog('C', 'bootstrap.js:click', 'external link intercepted', {{
            href: url.href.slice(0, 200),
            downloadAttr: el.getAttribute('download')
        }});
        // #endregion
        e.preventDefault();
        e.stopImmediatePropagation();
        window.open(url.href, '_blank', 'noopener,noreferrer');
    }}, true);
}})();
"#
    )
}

struct AdblockState {
    enabled: Mutex<HashMap<String, bool>>,
}

impl AdblockState {
    fn new() -> Self {
        let mut map = HashMap::new();
        map.insert("linkedin".to_string(), true);
        map.insert("x".to_string(), true);
        Self {
            enabled: Mutex::new(map),
        }
    }

    fn is_enabled(&self, service_id: &str) -> bool {
        self.enabled
            .lock()
            .unwrap()
            .get(service_id)
            .copied()
            .unwrap_or(false)
    }

    fn set_enabled(&self, service_id: &str, enabled: bool) {
        self.enabled
            .lock()
            .unwrap()
            .insert(service_id.to_string(), enabled);
    }
}

/// Services whose feeds can hide non-English posts.
const LANG_FILTER_SERVICES: &[&str] = &["linkedin", "bluesky", "x"];

/// "Hide non-English posts" per service. Off by default; the URL bar owns the
/// persisted value and pushes it here at startup and on every toggle.
struct LangFilterState {
    enabled: Mutex<HashMap<String, bool>>,
}

impl LangFilterState {
    fn new() -> Self {
        Self {
            enabled: Mutex::new(HashMap::new()),
        }
    }

    fn is_enabled(&self, service_id: &str) -> bool {
        self.enabled
            .lock()
            .unwrap()
            .get(service_id)
            .copied()
            .unwrap_or(false)
    }

    fn set_enabled(&self, service_id: &str, enabled: bool) {
        self.enabled
            .lock()
            .unwrap()
            .insert(service_id.to_string(), enabled);
    }
}

/// LinkedIn feed focus (hide strangers' posts and "Followed by" posts). On by
/// default; the URL bar owns the persisted value and pushes it here at
/// startup and on every change.
struct LinkedInFocusState {
    enabled: std::sync::atomic::AtomicBool,
}

impl LinkedInFocusState {
    fn new() -> Self {
        Self {
            enabled: std::sync::atomic::AtomicBool::new(true),
        }
    }

    fn get(&self) -> bool {
        self.enabled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set(&self, on: bool) {
        self.enabled.store(on, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Tracking prevention: STRICT in normal use, BALANCED while any tab is on a
/// sign-in / verification page.
///
/// STRICT (Edge's strictest built-in tracker blocking) runs every service
/// fine once logged in, but it broke X's login on 2026-11-04: it classes X's
/// own CDN (abs.twimg.com) as a cross-site tracker and blocks a script chunk
/// the login flow needs ("Continue" does nothing). The level belongs to the
/// shared profile, so it cannot differ per tab; instead it is relaxed for as
/// long as some tab sits on a login URL and restored when none does.
struct TrackingState {
    login_tabs: Mutex<std::collections::HashSet<String>>,
    applied_relaxed: Mutex<Option<bool>>,
}

impl TrackingState {
    fn new() -> Self {
        Self {
            login_tabs: Mutex::new(std::collections::HashSet::new()),
            applied_relaxed: Mutex::new(None),
        }
    }

    fn wants_relaxed(&self) -> bool {
        !self.login_tabs.lock().unwrap().is_empty()
    }
}

/// Sign-in, verification and account-recovery pages of the services we host.
fn is_login_url(url: &url::Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let path = url.path().to_ascii_lowercase();
    let on = |h: &str| host == h || host.ends_with(&format!(".{h}"));
    if on("accounts.google.com") || on("appleid.apple.com") {
        return true;
    }
    if on("x.com") || on("twitter.com") {
        return path.starts_with("/i/flow/")
            || path.starts_with("/i/jf/onboarding")
            || path.starts_with("/login")
            || path.starts_with("/account/access")
            || path.starts_with("/i/verify");
    }
    if on("linkedin.com") {
        return path.starts_with("/login")
            || path.starts_with("/checkpoint")
            || path.starts_with("/uas/")
            || path.starts_with("/authwall");
    }
    if on("facebook.com") || on("messenger.com") {
        return path.starts_with("/login")
            || path.starts_with("/checkpoint")
            || path.starts_with("/two_step_verification")
            || path.starts_with("/recover");
    }
    if on("bsky.app") {
        return path.starts_with("/signin") || path.starts_with("/login");
    }
    false
}

fn set_tracking_level(webview: &tauri::Webview, relaxed: bool) {
    let _ = webview.with_webview(move |platform| {
        #[cfg(windows)]
        unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2Profile3, ICoreWebView2_13,
                COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED,
                COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT,
            };
            use windows::core::Interface;
            let level = if relaxed {
                COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED
            } else {
                COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT
            };
            if let Ok(core) = platform.controller().CoreWebView2() {
                if let Ok(core13) = core.cast::<ICoreWebView2_13>() {
                    if let Ok(profile) = core13.Profile() {
                        if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
                            let _ = p3.SetPreferredTrackingPreventionLevel(level);
                        }
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (platform, relaxed);
        }
    });
}

/// Applies the wanted level through whichever service webview exists (the
/// profile is shared, so one is enough). `force` re-applies even if unchanged,
/// used for a freshly created webview.
fn sync_tracking_level(app: &tauri::AppHandle, via: Option<&tauri::Webview>, force: bool) {
    let state = app.state::<TrackingState>();
    let relaxed = state.wants_relaxed();
    {
        let mut applied = state.applied_relaxed.lock().unwrap();
        if !force && *applied == Some(relaxed) {
            return;
        }
        *applied = Some(relaxed);
    }
    if let Some(wv) = via {
        set_tracking_level(wv, relaxed);
        return;
    }
    for svc in SERVICES {
        if let Some(wv) = app.get_webview(svc.id) {
            set_tracking_level(&wv, relaxed);
            return;
        }
    }
}

/// Called for every top-level navigation a tab starts.
fn note_tab_url_for_tracking(app: &tauri::AppHandle, service_id: &str, url: &url::Url) {
    if url.scheme() != "http" && url.scheme() != "https" {
        return;
    }
    {
        let state = app.state::<TrackingState>();
        let mut tabs = state.login_tabs.lock().unwrap();
        if is_login_url(url) {
            tabs.insert(service_id.to_string());
        } else {
            tabs.remove(service_id);
        }
    }
    sync_tracking_level(app, None, false);
}

fn lang_filter_eval_js(hide: bool) -> String {
    format!(
        "if (typeof window.__tbSetHideForeign === 'function') window.__tbSetHideForeign({hide});"
    )
}


/// Mute state: one global master switch plus per-service overrides.
///
/// A service is muted when the master is on OR that service is individually
/// muted, so muting Messenger alone never silences Calendar and vice versa.
struct MuteState {
    muted: Mutex<bool>,
    per_service: Mutex<HashMap<String, bool>>,
}

impl MuteState {
    fn new() -> Self {
        Self {
            muted: Mutex::new(false),
            per_service: Mutex::new(HashMap::new()),
        }
    }

    fn is_muted(&self) -> bool {
        *self.muted.lock().unwrap()
    }

    fn set_muted(&self, muted: bool) {
        *self.muted.lock().unwrap() = muted;
    }

    /// Effective mute for one service: master OR that service's own setting.
    fn is_service_muted(&self, service_id: &str) -> bool {
        if self.is_muted() {
            return true;
        }
        self.per_service
            .lock()
            .unwrap()
            .get(service_id)
            .copied()
            .unwrap_or(false)
    }

    fn set_service_muted(&self, service_id: &str, muted: bool) {
        self.per_service
            .lock()
            .unwrap()
            .insert(service_id.to_string(), muted);
    }

    fn per_service_snapshot(&self) -> HashMap<String, bool> {
        self.per_service.lock().unwrap().clone()
    }

    fn replace_per_service(&self, map: HashMap<String, bool>) {
        *self.per_service.lock().unwrap() = map;
    }
}

struct LinkedInSortState {
    /// "recent" or "top"
    sort: Mutex<String>,
}

impl LinkedInSortState {
    fn new() -> Self {
        Self {
            sort: Mutex::new("recent".to_string()),
        }
    }

    fn get(&self) -> String {
        self.sort.lock().unwrap().clone()
    }

    fn set(&self, sort: &str) {
        let normalized = if sort.eq_ignore_ascii_case("top") {
            "top"
        } else {
            "recent"
        };
        *self.sort.lock().unwrap() = normalized.to_string();
    }
}

struct NotifyState {
    tracked: Mutex<HashMap<String, bool>>,
    counts: Mutex<HashMap<String, u32>>,
}

impl NotifyState {
    fn new() -> Self {
        let mut tracked = HashMap::new();
        tracked.insert("whatsapp".to_string(), true);
        tracked.insert("messenger".to_string(), true);
        Self {
            tracked: Mutex::new(tracked),
            counts: Mutex::new(HashMap::new()),
        }
    }

    fn set_tracked(&self, service_id: &str, enabled: bool) {
        self.tracked
            .lock()
            .unwrap()
            .insert(service_id.to_string(), enabled);
        if !enabled {
            self.counts.lock().unwrap().insert(service_id.to_string(), 0);
        }
    }

    fn set_count(&self, service_id: &str, count: u32) -> bool {
        let mut map = self.counts.lock().unwrap();
        let prev = map.get(service_id).copied().unwrap_or(0);
        map.insert(service_id.to_string(), count);
        prev != count
    }

    fn tracked_snapshot(&self) -> HashMap<String, bool> {
        self.tracked.lock().unwrap().clone()
    }

    fn replace_tracked(&self, tracked: HashMap<String, bool>) {
        *self.tracked.lock().unwrap() = tracked;
    }
}

struct AppPrefsState {
    unload_secs: Mutex<u64>,
}

impl AppPrefsState {
    fn new() -> Self {
        Self {
            unload_secs: Mutex::new(DEFAULT_COLD_UNLOAD_SECS),
        }
    }

    fn get_unload_secs(&self) -> u64 {
        let secs = *self.unload_secs.lock().unwrap();
        secs.clamp(30, 3600)
    }

    fn set_unload_secs(&self, secs: u64) {
        *self.unload_secs.lock().unwrap() = secs.clamp(30, 3600);
    }
}

struct ServiceUrlState {
    urls: Mutex<HashMap<String, String>>,
}

impl ServiceUrlState {
    fn new() -> Self {
        Self {
            urls: Mutex::new(HashMap::new()),
        }
    }

    fn set_url(&self, service_id: &str, url: &str) {
        self.urls
            .lock()
            .unwrap()
            .insert(service_id.to_string(), url.to_string());
    }

    fn get_url(&self, service_id: &str) -> Option<String> {
        self.urls.lock().unwrap().get(service_id).cloned()
    }

    fn snapshot(&self) -> HashMap<String, String> {
        self.urls.lock().unwrap().clone()
    }

    fn replace(&self, urls: HashMap<String, String>) {
        *self.urls.lock().unwrap() = urls;
    }
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UnreadPayload {
    service_id: String,
    count: u32,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ActiveServicePayload {
    service_id: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableStatePayload {
    unload_seconds: u64,
    service_urls: HashMap<String, String>,
    linkedin_sort: String,
    notify_tracked: HashMap<String, bool>,
    /// Per-service mute overrides. `default` so payloads exported before this
    /// field existed still deserialize instead of failing the whole restore.
    #[serde(default)]
    service_mutes: HashMap<String, bool>,
}

fn parse_tb_unread_marker(title: &str) -> Option<u32> {
    // Title encodes: …\u{2063}TB123\u{2063}
    let marker = '\u{2063}';
    let mut search = title;
    while let Some(start) = search.find(marker) {
        let after_marker = &search[start + marker.len_utf8()..];
        if let Some(rest) = after_marker.strip_prefix("TB") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let after_digits = &rest[digits.len()..];
                if after_digits.starts_with(marker) {
                    return digits.parse().ok();
                }
            }
        }
        search = &search[start + marker.len_utf8()..];
    }
    None
}

fn apply_mute_to_webview(webview: &tauri::Webview, muted: bool) {
    let muted = muted;
    let _ = webview.with_webview(move |platform| {
        #[cfg(windows)]
        unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
            use windows::core::Interface;
            if let Ok(core) = platform.controller().CoreWebView2() {
                if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
                    let _ = core8.SetIsMuted(muted);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (platform, muted);
        }
    });
}

/// Re-applies the effective mute (master OR per-service) to every live tab.
fn apply_mute_to_all_services(app: &tauri::AppHandle) {
    let state = app.state::<MuteState>();
    for svc in SERVICES {
        if let Some(wv) = app.get_webview(svc.id) {
            apply_mute_to_webview(&wv, state.is_service_muted(svc.id));
        }
    }
}

fn service_should_keep_loaded(_app: &tauri::AppHandle, svc: &Service) -> bool {
    tab_stays_loaded(svc)
}

fn tab_stays_loaded(svc: &Service) -> bool {
    if svc.keep_loaded {
        return true;
    }
    // Messaging tabs stay hot whatever their notify mode: the sidebar shows
    // their unread count in every mode, and a cold (about:blank) tab would
    // freeze that count at a stale number. A tab the user switched off is
    // closed outright by unload_service, so this costs nothing for it.
    svc.id == "whatsapp" || svc.id == "messenger"
}

fn emit_unread(app: &tauri::AppHandle, service_id: &str, count: u32) {
    let _ = app.emit(
        "tb-unread",
        UnreadPayload {
            service_id: service_id.to_string(),
            count,
        },
    );
}

fn update_tray_unread_tooltip(app: &tauri::AppHandle) {
    let notify = app.state::<NotifyState>();
    let counts = notify.counts.lock().unwrap();
    let total: u32 = counts.values().copied().sum();
    let tooltip = if total > 0 {
        format!("Tabburrito - {total} unread DM")
    } else {
        "Tabburrito".to_string()
    };
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

fn emit_active_service(app: &tauri::AppHandle, service_id: &str) {
    let _ = app.emit(
        "tb-active-service",
        ActiveServicePayload {
            service_id: service_id.to_string(),
        },
    );
}

fn current_unload_after(app: &tauri::AppHandle) -> Duration {
    Duration::from_secs(app.state::<AppPrefsState>().get_unload_secs())
}

fn resolve_service_url(app: &tauri::AppHandle, svc: &Service) -> Result<url::Url, String> {
    if let Some(saved) = app.state::<ServiceUrlState>().get_url(svc.id) {
        return saved.parse().map_err(|e: url::ParseError| e.to_string());
    }
    svc.url.parse().map_err(|e: url::ParseError| e.to_string())
}

/// Whether a URL is worth remembering as "where this tab was".
///
/// Restoring to an auth/callback URL would drop the user mid-login on the next
/// load, and blob:/data: URLs are not addressable at all after a reload.
fn is_restorable_url(url: &url::Url) -> bool {
    if url.scheme() != "https" && url.scheme() != "http" {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    const TRANSIENT: &[&str] = &[
        "/login", "/logout", "/signin", "/sign-in", "/auth", "/oauth",
        "/checkpoint", "/challenge", "/callback", "/x/init",
    ];
    !TRANSIENT.iter().any(|frag| path.contains(frag))
}

fn set_service_url_override(app: &tauri::AppHandle, service_id: &str, url: &str) {
    app.state::<ServiceUrlState>().set_url(service_id, url);
}

fn handle_service_title_changed(app: &tauri::AppHandle, service_id: &str, title: String) {
    // The unread COUNT is always reported for the messaging tabs; whether a
    // popup notification follows is the sidebar's notify-mode decision.
    // (Gating the count on notify mode hid the WhatsApp badge whenever
    // notifications were off — 2026-11-04.)
    let notify = app.state::<NotifyState>();
    let Some(count) = parse_tb_unread_marker(&title) else {
        return;
    };
    if notify.set_count(service_id, count) {
        emit_unread(app, service_id, count);
        update_tray_unread_tooltip(app);
    }
}

fn linkedin_feed_sort_eval_js(sort: &str) -> String {
    let sort = if sort.eq_ignore_ascii_case("top") {
        "top"
    } else {
        "recent"
    };
    let mut js = String::with_capacity(LINKEDIN_FEED_SORT_JS.len() + 64);
    js.push_str("window.__tbLinkedInSort = '");
    js.push_str(sort);
    js.push_str("';\n");
    js.push_str(LINKEDIN_FEED_SORT_JS);
    js
}

fn apply_linkedin_sort_to_webview(app: &tauri::AppHandle) {
    let sort = app.state::<LinkedInSortState>().get();
    if let Some(wv) = app.get_webview("linkedin") {
        // Prefer in-page apply helper if already injected; otherwise inject full script.
        // Build via push_str so JS braces are not interpreted by format!.
        let mut js = String::with_capacity(LINKEDIN_FEED_SORT_JS.len() + 160);
        js.push_str("window.__tbLinkedInSort = '");
        js.push_str(&sort);
        js.push_str("';\n");
        js.push_str("if (typeof window.__tbApplyLinkedInSort === 'function') {");
        js.push_str(" window.__tbApplyLinkedInSort(window.__tbLinkedInSort);");
        js.push_str(" } else {\n");
        js.push_str(LINKEDIN_FEED_SORT_JS);
        js.push_str("\n}");
        let _ = wv.eval(js);
    }
}

struct WebviewState {
    loaded: Mutex<HashMap<String, bool>>,
    hidden_at: Mutex<HashMap<String, Instant>>,
}

impl WebviewState {
    fn new() -> Self {
        Self {
            loaded: Mutex::new(HashMap::new()),
            hidden_at: Mutex::new(HashMap::new()),
        }
    }

    fn is_loaded(&self, service_id: &str) -> bool {
        self.loaded
            .lock()
            .unwrap()
            .get(service_id)
            .copied()
            .unwrap_or(false)
    }

    fn set_loaded(&self, service_id: &str, loaded: bool) {
        self.loaded
            .lock()
            .unwrap()
            .insert(service_id.to_string(), loaded);
    }

    fn mark_hidden(&self, service_id: &str) {
        self.hidden_at
            .lock()
            .unwrap()
            .entry(service_id.to_string())
            .or_insert_with(Instant::now);
    }

    fn mark_visible(&self, service_id: &str) {
        self.hidden_at.lock().unwrap().remove(service_id);
    }

    /// The service currently on screen. A loaded service is visible exactly
    /// when it has no `hidden_at` timestamp.
    fn visible_service(&self) -> Option<String> {
        let hidden = self.hidden_at.lock().unwrap();
        let loaded = self.loaded.lock().unwrap();
        SERVICES
            .iter()
            .find(|svc| {
                loaded.get(svc.id).copied().unwrap_or(false) && !hidden.contains_key(svc.id)
            })
            .map(|svc| svc.id.to_string())
    }

    fn hidden_for(&self, service_id: &str) -> Option<Duration> {
        self.hidden_at
            .lock()
            .unwrap()
            .get(service_id)
            .map(|instant| instant.elapsed())
    }
}

fn service_by_id(id: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|svc| svc.id == id)
}

fn host_matches(host: &str, allowed_host: &str) -> bool {
    host == allowed_host || host.ends_with(&format!(".{allowed_host}"))
}

fn linkedin_safety_destination(url: &url::Url) -> Option<String> {
    if host_matches(url.host_str().unwrap_or_default(), "linkedin.com")
        && url.path().trim_end_matches('/') == "/safety/go"
    {
        return url
            .query_pairs()
            .find(|(key, value)| key == "url" && !value.is_empty())
            .map(|(_, destination)| destination.into_owned());
    }

    None
}

fn facebook_redirect_destination(url: &url::Url) -> Option<String> {
    if host_matches(url.host_str().unwrap_or_default(), "facebook.com")
        && url.path().trim_end_matches('/') == "/l.php"
    {
        return url
            .query_pairs()
            .find(|(key, value)| key == "u" && !value.is_empty())
            .map(|(_, destination)| destination.into_owned());
    }

    None
}

fn whatsapp_link_destination(url: &url::Url) -> Option<String> {
    if !host_matches(url.host_str().unwrap_or_default(), "whatsapp.com") {
        return None;
    }

    let path = url.path();
    if path.contains("/secure/link") || path.trim_end_matches('/') == "/link" {
        return url
            .query_pairs()
            .find(|(key, value)| (key == "url" || key == "link") && !value.is_empty())
            .map(|(_, destination)| destination.into_owned());
    }

    None
}

fn redirect_wrapper_destination(url: &url::Url) -> Option<String> {
    linkedin_safety_destination(url)
        .or_else(|| facebook_redirect_destination(url))
        .or_else(|| whatsapp_link_destination(url))
}

/// Kinds of address that may be handed to Windows (or to `open`/`xdg-open`).
/// Everything else is refused.
const EXTERNAL_SCHEMES: &[&str] = &[
    "http", "https", "mailto", "tel", "sms", "whatsapp", "geo",
];

fn is_openable_externally(url: &url::Url) -> bool {
    EXTERNAL_SCHEMES.contains(&url.scheme())
        && (!matches!(url.scheme(), "http" | "https") || url.host_str().is_some())
}

/// The address to open outside the app, or None when nothing may be opened.
///
/// A redirect page ("you are leaving ...") is skipped only when what it points
/// at is itself a permitted address; otherwise the redirect page is opened.
fn external_target(url: &url::Url) -> Option<String> {
    let target = redirect_wrapper_destination(url)
        .and_then(|destination| url::Url::parse(&destination).ok())
        .filter(is_openable_externally)
        .or_else(|| is_openable_externally(url).then(|| url.clone()))?;
    // Passed on in encoded form: mailto: and similar addresses keep quotes and
    // spaces as they are.
    Some(target.as_str().replace('"', "%22").replace(' ', "%20"))
}

fn open_external_url(url: &url::Url) {
    let Some(target) = external_target(url) else {
        #[cfg(debug_assertions)]
        eprintln!("[Tabburrito] refused to open a {}: address", url.scheme());
        return;
    };
    #[cfg(target_os = "windows")]
    {
        let _spawn_result = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", target.as_str()])
            .spawn();
        #[cfg(debug_assertions)]
        if let Err(err) = _spawn_result {
            eprintln!("[Tabburrito] failed to open external URL: {err}");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener).arg(target).spawn();
    }
}

enum NavigationDecision {
    AllowInWebview,
    DenySilently,
    OpenExternal,
}

fn navigation_decision(service: &Service, url: &url::Url) -> NavigationDecision {
    if url.scheme() == "javascript" {
        return NavigationDecision::DenySilently;
    }

    if matches!(
        url.scheme(),
        "mailto" | "tel" | "sms" | "whatsapp" | "geo"
    ) {
        return NavigationDecision::OpenExternal;
    }

    if redirect_wrapper_destination(url).is_some() {
        return NavigationDecision::OpenExternal;
    }

    match url.scheme() {
        "http" | "https" => {
            let Some(host) = url.host_str() else {
                return NavigationDecision::AllowInWebview;
            };

            if service
                .internal_hosts
                .iter()
                .any(|allowed_host| host_matches(host, allowed_host))
            {
                NavigationDecision::AllowInWebview
            } else {
                NavigationDecision::OpenExternal
            }
        }
        "about" | "data" | "blob" | "devtools" => NavigationDecision::AllowInWebview,
        _ => NavigationDecision::DenySilently,
    }
}

fn should_open_in_service(service: &Service, url: &url::Url) -> bool {
    matches!(
        navigation_decision(service, url),
        NavigationDecision::AllowInWebview
    )
}

/// Checks an address that is about to be stored as a tab's own address: it has
/// to be a web page of that service. http is raised to https.
fn service_home_url(service: &Service, raw: &str) -> Result<url::Url, String> {
    let mut parsed = url::Url::parse(raw).map_err(|e| format!("{}: {e}", service.id))?;
    if parsed.scheme() == "http" {
        let _ = parsed.set_scheme("https");
    }
    if parsed.scheme() != "https" || !should_open_in_service(service, &parsed) {
        return Err(format!(
            "{}: the address must be an https page of that service",
            service.id
        ));
    }
    Ok(parsed)
}

/// Same check for a whole set, as found in a backup. Tabs this version does not
/// know are left out; one bad address refuses the set, so nothing is half applied.
fn checked_service_urls(
    urls: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let mut checked = HashMap::new();
    for (id, raw) in urls {
        if let Some(service) = service_by_id(id) {
            checked.insert(id.clone(), service_home_url(service, raw)?.to_string());
        }
    }
    Ok(checked)
}

fn handle_navigation(service: &Service, url: &url::Url) -> bool {
    match navigation_decision(service, url) {
        NavigationDecision::AllowInWebview => true,
        NavigationDecision::DenySilently => false,
        NavigationDecision::OpenExternal => {
            open_external_url(url);
            false
        }
    }
}

fn service_bounds(window: &tauri::Window) -> (LogicalPosition<f64>, LogicalSize<f64>) {
    let scale = window.scale_factor().unwrap_or(1.0);
    let win_size = window
        .inner_size()
        .unwrap_or(tauri::PhysicalSize::new(1920, 1080));
    let (w, h) = (
        win_size.width as f64 / scale,
        win_size.height as f64 / scale,
    );
    let content_w = w - SIDEBAR_W;
    (
        LogicalPosition::new(SIDEBAR_W, URLBAR_H),
        LogicalSize::new(content_w, h - URLBAR_H),
    )
}

/// Shows/hides the settings panel.
///
/// Settings live in their own webview rather than in the sidebar because the
/// sidebar is a fixed 56px-wide strip — far too narrow for a form. This one
/// covers the content area, like a modal over the active service.
#[tauri::command]
async fn toggle_settings(app: tauri::AppHandle, show: bool) -> Result<(), String> {
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    if let Some(wv) = app.get_webview("settings") {
        if show {
            let (position, size) = service_bounds(&window);
            let _ = wv.set_position(position);
            let _ = wv.set_size(size);
            wv.show().map_err(|e| e.to_string())?;
            wv.set_focus().map_err(|e| e.to_string())?;
        } else {
            wv.hide().map_err(|e| e.to_string())?;
            // Return focus to the service the user was on.
            if let Some(active) = app.state::<WebviewState>().visible_service() {
                if let Some(svc_wv) = app.get_webview(&active) {
                    let _ = svc_wv.set_focus();
                }
            }
        }
        return Ok(());
    }

    if !show {
        return Ok(());
    }

    let (position, size) = service_bounds(&window);
    let builder = WebviewBuilder::new("settings", WebviewUrl::App("settings.html".into()))
        .data_directory(shell_webview_data_dir())
        .auto_resize();
    let wv = window
        .add_child(builder, position, size)
        .map_err(|e| e.to_string())?;
    wv.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

fn create_service_webview(app: &tauri::AppHandle, service: &'static Service) -> Result<(), String> {
    if app.get_webview(service.id).is_some() {
        return Ok(());
    }
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let (position, size) = service_bounds(&window);
    let url = resolve_service_url(app, service)?;

    let navigation_service_nav = service;
    let navigation_service_window = service;
    let app_handle_for_window = app.clone();
    let app_handle_for_nav = app.clone();
    let service_id = service.id.to_string();
    let link_script = external_link_bootstrap_js(service.internal_hosts);
    let download_service_id = service.id.to_string();
    let mut init_scripts = link_script;
    // Cookie/consent banners: every service, every frame, at document start so
    // the banner is gone before first paint instead of flashing.
    init_scripts.push('\n');
    init_scripts.push_str(COOKIE_CONSENT_JS);
    if service.id == "whatsapp" || service.id == "messenger" {
        init_scripts.push('\n');
        init_scripts.push_str(UNREAD_BOOTSTRAP_JS);
    }
    // Non-English filter: document start, because on Bluesky it must wrap
    // fetch before the app's first feed request. Inert until switched on.
    if LANG_FILTER_SERVICES.contains(&service.id) {
        init_scripts.push('\n');
        init_scripts.push_str(FOREIGN_FILTER_JS);
    }
    if let Some(ai_js) = ai_hide_js(service.id) {
        init_scripts.push('\n');
        init_scripts.push_str(&ai_js);
    }
    // Paste helpers: image paste where the site lacks it, and Ctrl+Shift+V
    // plain-text paste everywhere it makes sense.
    //
    // Injected at document start (not on_page_load) so the handler is live
    // before the user can reach a composer, and survives client-side
    // navigation without a full page load.
    if PASTE_HELPER_SERVICES.contains(&service.id) {
        init_scripts.push('\n');
        // WhatsApp Web already accepts pasted images natively (verified
        // 2026-08-05), so intercepting there would double-attach the file.
        // Those services get the plain-text paste only.
        if NATIVE_IMAGE_PASTE_SERVICES.contains(&service.id) {
            init_scripts.push_str("window.__tbPasteImageNative = true;\n");
        }
        init_scripts.push_str(PASTE_HELPERS_JS);
    }
    let mut builder = WebviewBuilder::new(service.id, WebviewUrl::External(url))
        .user_agent(chrome_ua())
        .data_directory(webview_data_dir())
        .auto_resize()
        .zoom_hotkeys_enabled(true)
        .initialization_script_for_all_frames(init_scripts)
        .on_download(move |_webview, event| {
            match event {
                DownloadEvent::Requested { url, destination } => {
                    // #region agent log
                    agent_debug_log(
                        "A",
                        "main.rs:on_download",
                        "download requested",
                        serde_json::json!({
                            "service": download_service_id.as_str(),
                            "url": url.as_str(),
                            "destination": destination.display().to_string(),
                            "fileName": destination.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        }),
                    );
                    // #endregion

                    let suggested_name = destination
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("download")
                        .to_string();

                    let initial_dir = destination.parent().filter(|p| p.exists());
                    match show_save_file_dialog(&suggested_name, initial_dir) {
                        Some(path) => {
                            // #region agent log
                            agent_debug_log(
                                "A",
                                "main.rs:on_download",
                                "save dialog accepted",
                                serde_json::json!({
                                    "service": download_service_id.as_str(),
                                    "path": path.display().to_string(),
                                }),
                            );
                            // #endregion
                            *destination = path;
                            true
                        }
                        None => {
                            // #region agent log
                            agent_debug_log(
                                "A",
                                "main.rs:on_download",
                                "save dialog cancelled",
                                serde_json::json!({
                                    "service": download_service_id.as_str(),
                                    "url": url.as_str(),
                                }),
                            );
                            // #endregion
                            false
                        }
                    }
                }
                DownloadEvent::Finished { url, path, success } => {
                    // #region agent log
                    agent_debug_log(
                        "A",
                        "main.rs:on_download",
                        "download finished",
                        serde_json::json!({
                            "service": download_service_id.as_str(),
                            "url": url.as_str(),
                            "path": path.as_ref().map(|p| p.display().to_string()),
                            "success": success,
                        }),
                    );
                    // #endregion
                    true
                }
                _ => true,
            }
        })
        .on_navigation(move |url| {
            // #region agent log
            let host = url.host_str().unwrap_or("");
            let path = url.path();
            if path.contains("download")
                || host.contains("mmg")
                || host.contains("media")
                || url.scheme() == "blob"
            {
                let decision = match navigation_decision(navigation_service_nav, &url) {
                    NavigationDecision::AllowInWebview => "allow",
                    NavigationDecision::DenySilently => "deny",
                    NavigationDecision::OpenExternal => "external",
                };
                agent_debug_log(
                    "E",
                    "main.rs:on_navigation",
                    "nav candidate for download",
                    serde_json::json!({
                        "service": navigation_service_nav.id,
                        "url": url.as_str(),
                        "decision": decision,
                    }),
                );
            }
            // #endregion
            let allowed = handle_navigation(navigation_service_nav, &url);
            if allowed {
                note_tab_url_for_tracking(&app_handle_for_nav, navigation_service_nav.id, &url);
            }
            // Remember where the user actually is, so a tab that gets
            // unloaded for memory comes back to the same place instead of
            // resetting to the service root. Only ordinary http(s) page
            // navigations qualify — blob:/data: and auth round-trips are not
            // somewhere we could meaningfully return to.
            if allowed && is_restorable_url(&url) {
                set_service_url_override(
                    &app_handle_for_nav,
                    navigation_service_nav.id,
                    url.as_str(),
                );
            }
            allowed
        })
        .on_new_window(move |url, features| {
            // A genuine popup (OAuth, share dialog, etc.) carries an explicit
            // size from window.open(). Middle-click, ctrl-click, right-click
            // "open in new tab", and plain target="_blank" links do not — those
            // are real new-tab intents, and the user wants them in the browser
            // rather than navigating this webview away from the current page.
            let is_popup = features.size().is_some();
            if is_popup && should_open_in_service(navigation_service_window, &url) {
                if let Some(wv) = app_handle_for_window.get_webview(service_id.as_str()) {
                    let _ = wv.navigate(url);
                }
            } else {
                open_external_url(&url);
            }
            NewWindowResponse::Deny
        });

    if service.id == "whatsapp" || service.id == "messenger" {
        let app_for_title = app.clone();
        let title_svc_id = service.id.to_string();
        builder = builder.on_document_title_changed(move |_webview, title| {
            handle_service_title_changed(&app_for_title, &title_svc_id, title);
        });
    }

    if service.id == "linkedin" || service.id == "x" || service.id == "bluesky" {
        let app_handle_for_page = app.clone();
        let svc_id = service.id.to_string();
        builder = builder.on_page_load(move |webview, payload| {
            if payload.event() != PageLoadEvent::Finished {
                return;
            }
            let adblock_on = app_handle_for_page
                .state::<AdblockState>()
                .is_enabled(&svc_id);
            if svc_id == "linkedin" {
                if adblock_on {
                    let _ = webview.eval(LINKEDIN_ADBLOCK_JS);
                }
                let sort = app_handle_for_page.state::<LinkedInSortState>().get();
                let _ = webview.eval(linkedin_feed_sort_eval_js(&sort));
                let focus = app_handle_for_page.state::<LinkedInFocusState>().get();
                let _ = webview.eval(linkedin_focus_eval_js(focus));
            } else if svc_id == "x" && adblock_on {
                let _ = webview.eval(X_CLEANUP_JS);
            }
            let hide = app_handle_for_page
                .state::<LangFilterState>()
                .is_enabled(&svc_id);
            let _ = webview.eval(lang_filter_eval_js(hide));
        });
    }

    let wv = window
        .add_child(builder, position, size)
        .map_err(|e| e.to_string())?;
    wv.hide().map_err(|e| e.to_string())?;
    sync_tracking_level(app, Some(&wv), true);
    app.state::<WebviewState>().set_loaded(service.id, true);
    app.state::<WebviewState>().mark_hidden(service.id);
    apply_mute_to_webview(&wv, app.state::<MuteState>().is_service_muted(service.id));
    Ok(())
}

#[tauri::command]
async fn show_service(app: tauri::AppHandle, label: String) -> Result<(), String> {
    let state = app.state::<WebviewState>();
    if let Some(service) = service_by_id(&label) {
        create_service_webview(&app, service)?;
    }
    for svc in SERVICES {
        if let Some(wv) = app.get_webview(svc.id) {
            if svc.id == label.as_str() {
                state.mark_visible(svc.id);
                wv.show().map_err(|e| e.to_string())?;
                wv.set_focus().map_err(|e| e.to_string())?;
                if !state.is_loaded(svc.id) {
                    let url = resolve_service_url(&app, svc)?;
                    wv.navigate(url).map_err(|e| e.to_string())?;
                    state.set_loaded(svc.id, true);
                }
            } else {
                let _ = wv.hide();
                if service_should_keep_loaded(&app, svc) {
                    state.mark_visible(svc.id);
                } else {
                    let hidden_for = state.hidden_for(svc.id);
                    state.mark_hidden(svc.id);
                    if state.is_loaded(svc.id)
                        && hidden_for.is_some_and(|elapsed| elapsed >= current_unload_after(&app))
                    {
                        let blank: url::Url = "about:blank"
                            .parse()
                            .map_err(|e: url::ParseError| e.to_string())?;
                        let _ = wv.navigate(blank);
                        state.set_loaded(svc.id, false);
                    }
                }
            }
        }
    }
    emit_active_service(&app, &label);
    Ok(())
}

#[tauri::command]
async fn refresh_service(app: tauri::AppHandle, label: String) -> Result<(), String> {
    if let Some(svc) = SERVICES.iter().find(|s| s.id == label.as_str()) {
        create_service_webview(&app, svc)?;
        if let Some(wv) = app.get_webview(svc.id) {
            let url = resolve_service_url(&app, svc)?;
            wv.navigate(url).map_err(|e| e.to_string())?;
            app.state::<WebviewState>().set_loaded(svc.id, true);
        }
    }
    Ok(())
}

#[tauri::command]
async fn navigate_service(app: tauri::AppHandle, label: String, url: String) -> Result<(), String> {
    let svc = service_by_id(&label).ok_or_else(|| "unknown service id".to_string())?;
    create_service_webview(&app, svc)?;
    if let Some(wv) = app.get_webview(&label) {
        let parsed: url::Url = url.parse().map_err(|e: url::ParseError| e.to_string())?;
        if parsed.as_str() == "about:blank" {
            wv.navigate(parsed).map_err(|e| e.to_string())?;
            app.state::<WebviewState>().set_loaded(&label, false);
            return Ok(());
        }
        if let Ok(home) = service_home_url(svc, parsed.as_str()) {
            set_service_url_override(&app, &label, home.as_str());
            wv.navigate(home).map_err(|e| e.to_string())?;
            app.state::<WebviewState>().set_loaded(&label, true);
        } else {
            open_external_url(&parsed);
        }
    }
    Ok(())
}

#[tauri::command]
async fn zoom_service(app: tauri::AppHandle, label: String, zoom: f64) -> Result<(), String> {
    let svc = service_by_id(&label).ok_or_else(|| "unknown service id".to_string())?;
    create_service_webview(&app, svc)?;
    if let Some(wv) = app.get_webview(&label) {
        wv.set_zoom(zoom).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn reload_service(app: tauri::AppHandle, label: String) -> Result<(), String> {
    if let Some(svc) = service_by_id(&label) {
        create_service_webview(&app, svc)?;
        if let Some(wv) = app.get_webview(&label) {
            let url = resolve_service_url(&app, svc)?;
            wv.navigate(url).map_err(|e| e.to_string())?;
            app.state::<WebviewState>().set_loaded(svc.id, true);
        }
    }
    Ok(())
}

#[tauri::command]
async fn set_adblock_service(
    app: tauri::AppHandle,
    service_id: String,
    enabled: bool,
) -> Result<(), String> {
    let state = app.state::<AdblockState>();
    state.set_enabled(&service_id, enabled);
    Ok(())
}

#[tauri::command]
async fn set_muted(app: tauri::AppHandle, muted: bool) -> Result<(), String> {
    app.state::<MuteState>().set_muted(muted);
    apply_mute_to_all_services(&app);
    Ok(())
}

/// Mutes one service without touching the others or the master switch.
#[tauri::command]
async fn set_service_muted(
    app: tauri::AppHandle,
    service_id: String,
    muted: bool,
) -> Result<(), String> {
    if service_by_id(&service_id).is_none() {
        return Err("unknown service id".to_string());
    }
    app.state::<MuteState>()
        .set_service_muted(&service_id, muted);
    apply_mute_to_all_services(&app);
    Ok(())
}

#[tauri::command]
async fn get_service_mutes(app: tauri::AppHandle) -> Result<HashMap<String, bool>, String> {
    Ok(app.state::<MuteState>().per_service_snapshot())
}

#[tauri::command]
async fn set_linkedin_feed_sort(app: tauri::AppHandle, sort: String) -> Result<(), String> {
    app.state::<LinkedInSortState>().set(&sort);
    apply_linkedin_sort_to_webview(&app);
    Ok(())
}

#[tauri::command]
async fn set_linkedin_focus(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    app.state::<LinkedInFocusState>().set(enabled);
    if let Some(wv) = app.get_webview("linkedin") {
        let _ = wv.eval(linkedin_focus_eval_js(enabled));
    }
    Ok(())
}

#[tauri::command]
async fn set_lang_filter(
    app: tauri::AppHandle,
    service_id: String,
    enabled: bool,
) -> Result<(), String> {
    if !LANG_FILTER_SERVICES.contains(&service_id.as_str()) {
        return Err("service has no language filter".to_string());
    }
    app.state::<LangFilterState>().set_enabled(&service_id, enabled);
    if let Some(wv) = app.get_webview(&service_id) {
        let _ = wv.eval(lang_filter_eval_js(enabled));
    }
    Ok(())
}

/// Turns a tab fully off: the webview is destroyed, so it holds no memory,
/// runs no scripts and reports nothing until it is shown again (show_service
/// recreates it on demand).
#[tauri::command]
async fn unload_service(app: tauri::AppHandle, service_id: String) -> Result<(), String> {
    if service_by_id(&service_id).is_none() {
        return Err("unknown service id".to_string());
    }
    if let Some(wv) = app.get_webview(&service_id) {
        wv.close().map_err(|e| e.to_string())?;
    }
    let state = app.state::<WebviewState>();
    state.set_loaded(&service_id, false);
    state.mark_hidden(&service_id);
    app.state::<TrackingState>().login_tabs.lock().unwrap().remove(&service_id);
    sync_tracking_level(&app, None, false);
    if app.state::<NotifyState>().set_count(&service_id, 0) {
        emit_unread(&app, &service_id, 0);
        update_tray_unread_tooltip(&app);
    }
    Ok(())
}

/// Creates (hidden) the webviews the sidebar wants warm at startup. The
/// sidebar decides, because it owns which tabs are switched off.
#[tauri::command]
async fn preload_services(app: tauri::AppHandle, service_ids: Vec<String>) -> Result<(), String> {
    // One failure must not stop the rest: show_service may be creating the
    // same webview concurrently at startup, and losing that race returns a
    // duplicate-label error for a tab that does exist.
    let mut errors = Vec::new();
    for id in service_ids {
        if let Some(svc) = service_by_id(&id) {
            if let Err(e) = create_service_webview(&app, svc) {
                if app.get_webview(svc.id).is_none() {
                    errors.push(format!("{id}: {e}"));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[tauri::command]
async fn set_unload_seconds(app: tauri::AppHandle, seconds: u64) -> Result<(), String> {
    app.state::<AppPrefsState>().set_unload_secs(seconds);
    Ok(())
}

// --- Updates ---------------------------------------------------------------
//
// Release-based self-update lives in updates.rs.

// --- Cache hygiene ---------------------------------------------------------
//
// WebView2's default disk cache is effectively unbounded, and the session
// folder had grown to 429 MB (Cache 217 MB + Code Cache 146 MB) for five
// tabs. That bloats every backup and serves no purpose for a dock whose tabs
// are long-lived web apps.
//
// Two measures: cap the cache while running, and purge it on exit.

/// Disk cache ceiling per profile, in bytes.
///
/// 20 MB. These are five long-lived web apps whose assets the cache mostly
/// re-fetches anyway on a version bump; the cache buys a slightly faster cold
/// start, not correctness. Lowered from 60 MB after the profile was still
/// reaching ~100 MB per profile in practice.
const DISK_CACHE_LIMIT_BYTES: u64 = 20 * 1024 * 1024;

/// Directories that are safe to delete: pure caches, regenerated on demand.
///
/// Deliberately EXCLUDES everything that carries a login. Cookies, Login
/// Data, Local/Session Storage, Preferences and Web Data all live elsewhere,
/// and IndexedDB is where WhatsApp keeps its session keys (26 MB) — deleting
/// it would force a QR re-scan, the exact thing this app exists to avoid.
/// "Service Worker\CacheStorage" and "ScriptCache" are caches; the sibling
/// "Database" directory holds SW registrations and is left alone.
const PURGEABLE_CACHE_DIRS: &[&str] = &[
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnGraphiteCache",
    "Default/DawnWebGPUCache",
    "Default/Service Worker/CacheStorage",
    "Default/Service Worker/ScriptCache",
    "GrShaderCache",
    "ShaderCache",
    "component_crx_cache",
    // Downloadable components, not user data. WebView2 re-fetches any of
    // these on demand if a page ever needs them.
    //
    // WidevineCdm is DRM playback (Netflix, Spotify) and was 21.6 MB PER
    // profile — nothing in this dock plays DRM media. Subresource Filter is
    // Chrome's ad-filtering ruleset (11.3 MB each), unused because the
    // blocker here is our own injected script. Speech Recognition and
    // hyphen-data likewise serve features these five tabs do not use.
    "WidevineCdm",
    "Subresource Filter",
    "Speech Recognition",
    "hyphen-data",
    "OnDeviceHeadSuggestModel",
    "SafetyTips",
    "Crashpad",
];

/// Deletes cache directories from every WebView2 profile under the data root.
///
/// Best-effort by design: a locked file must never block shutdown, and a
/// cache that survives one run is simply purged on the next.
fn purge_webview_caches() -> u64 {
    let root = data_root();
    let mut freed = 0u64;
    for profile in ["main", "shell"] {
        let base = root.join(profile).join("EBWebView");
        if !base.is_dir() {
            continue;
        }
        for rel in PURGEABLE_CACHE_DIRS {
            let dir = base.join(rel.replace('/', "\\"));
            if !dir.is_dir() {
                continue;
            }
            freed += dir_size(&dir);
            let _ = fs::remove_dir_all(&dir);
        }
        // Loose telemetry files (BrowserMetrics-spare.pma and friends) that
        // are recreated on demand — a couple of MB per profile.
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("BrowserMetrics") && entry.path().is_file() {
                    freed += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        // BrowserMetrics is also a directory in some builds.
        let metrics = base.join("BrowserMetrics");
        if metrics.is_dir() {
            freed += dir_size(&metrics);
            let _ = fs::remove_dir_all(&metrics);
        }
    }
    freed
}

fn dir_size(path: &std::path::Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

#[tauri::command]
async fn set_service_url(app: tauri::AppHandle, service_id: String, url: String) -> Result<(), String> {
    let svc = service_by_id(&service_id).ok_or_else(|| "unknown service id".to_string())?;
    let parsed = service_home_url(svc, &url)?;
    set_service_url_override(&app, &service_id, parsed.as_str());
    Ok(())
}

#[tauri::command]
async fn backup_portable_state(app: tauri::AppHandle) -> Result<String, String> {
    let payload = PortableStatePayload {
        unload_seconds: app.state::<AppPrefsState>().get_unload_secs(),
        service_urls: app.state::<ServiceUrlState>().snapshot(),
        linkedin_sort: app.state::<LinkedInSortState>().get(),
        notify_tracked: app.state::<NotifyState>().tracked_snapshot(),
        service_mutes: app.state::<MuteState>().per_service_snapshot(),
    };
    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
}

#[tauri::command]
async fn restore_portable_state(
    app: tauri::AppHandle,
    payload: String,
) -> Result<PortableStatePayload, String> {
    let mut parsed: PortableStatePayload =
        serde_json::from_str(&payload).map_err(|e| e.to_string())?;
    parsed.service_urls = checked_service_urls(&parsed.service_urls)?;
    // Returned to the page: it holds the lasting copy of these settings and
    // sends that copy back at the next start.
    let applied = parsed.clone();
    app.state::<AppPrefsState>().set_unload_secs(parsed.unload_seconds);
    app.state::<ServiceUrlState>().replace(parsed.service_urls);
    app.state::<LinkedInSortState>().set(&parsed.linkedin_sort);
    app.state::<NotifyState>().replace_tracked(parsed.notify_tracked.clone());
    for (service_id, enabled) in parsed.notify_tracked {
        if !enabled {
            emit_unread(&app, &service_id, 0);
        }
    }
    app.state::<MuteState>()
        .replace_per_service(parsed.service_mutes);
    apply_mute_to_all_services(&app);
    apply_linkedin_sort_to_webview(&app);
    Ok(applied)
}

#[tauri::command]
async fn set_notify_service(
    app: tauri::AppHandle,
    service_id: String,
    enabled: bool,
) -> Result<(), String> {
    let notify = app.state::<NotifyState>();
    notify.set_tracked(&service_id, enabled);
    if !enabled {
        emit_unread(&app, &service_id, 0);
    } else if let Some(svc) = service_by_id(&service_id) {
        // Ensure tracked messaging services exist and stay warm for polling.
        if svc.id == "whatsapp" || svc.id == "messenger" {
            create_service_webview(&app, svc)?;
            if let Some(wv) = app.get_webview(svc.id) {
                if !app.state::<WebviewState>().is_loaded(svc.id) {
                    // Go through resolve_service_url like every other
                    // navigation site: parsing svc.url directly ignores a
                    // saved per-service override, so enabling notifications
                    // silently reloaded the service at its default URL and
                    // discarded the user's selection (R-0062).
                    let url = resolve_service_url(&app, svc)?;
                    wv.navigate(url).map_err(|e| e.to_string())?;
                    app.state::<WebviewState>().set_loaded(svc.id, true);
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
async fn get_autostart_enabled(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_autostart_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    if enabled {
        app.autolaunch().enable().map_err(|e| e.to_string())
    } else {
        app.autolaunch().disable().map_err(|e| e.to_string())
    }
}

fn main() {
    // Cap WebView2's disk cache. Must be set before the runtime initializes,
    // hence the very top of main(). Without it the cache is effectively
    // unbounded — it had reached 363 MB across Cache + Code Cache alone.
    //
    // Appends rather than overwrites, so a value the user set outside the app
    // is preserved.
    #[cfg(windows)]
    {
        const KEY: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
        let cap = format!("--disk-cache-size={DISK_CACHE_LIMIT_BYTES}");
        let existing = std::env::var(KEY).unwrap_or_default();
        let combined = if existing.contains("--disk-cache-size") {
            existing
        } else if existing.trim().is_empty() {
            cap
        } else {
            format!("{existing} {cap}")
        };
        std::env::set_var(KEY, combined);
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(AdblockState::new())
        .manage(WebviewState::new())
        .manage(MuteState::new())
        .manage(LinkedInSortState::new())
        .manage(LinkedInFocusState::new())
        .manage(NotifyState::new())
        .manage(AppPrefsState::new())
        .manage(ServiceUrlState::new())
        .manage(LangFilterState::new())
        .manage(TrackingState::new())
        .manage(updates::UpdateState::default())
        .invoke_handler(tauri::generate_handler![
            show_service,
            refresh_service,
            navigate_service,
            zoom_service,
            reload_service,
            set_adblock_service,
            set_muted,
            set_linkedin_feed_sort,
            set_linkedin_focus,
            set_unload_seconds,
            set_service_url,
            backup_portable_state,
            restore_portable_state,
            set_notify_service,
            get_autostart_enabled,
            set_autostart_enabled,
            updates::get_update_status,
            updates::set_auto_update_enabled,
            updates::check_for_updates,
            updates::install_update,
            toggle_settings,
            set_service_muted,
            get_service_mutes,
            set_lang_filter,
            unload_service,
            preload_services,
        ])
        .setup(|app| {
            // Must run before any webview opens the data folder.
            migrate_legacy_data_dir();
            // Release-based updates: retire the old source-rebuild task,
            // then check GitHub at start and once a day (updates.rs).
            updates::start(app.handle());

            // Clear caches left by the previous run before any webview opens
            // the profile — WebView2 holds these directories open while
            // running, so shutdown is best-effort and startup is the reliable
            // point to reclaim the space.
            let freed = purge_webview_caches();
            if freed > 0 {
                println!(
                    "[Tabburrito] purged {} MB of WebView2 cache",
                    freed / (1024 * 1024)
                );
            }

            let window = tauri::window::WindowBuilder::new(app, "main")
                .title("Tabburrito")
                .inner_size(1200.0, 800.0)
                .min_inner_size(800.0, 600.0)
                .maximized(true)
                .visible(true)
                .build()?;

            // Use the actual window inner size (client area) for sizing
            // This prevents the webview from hiding behind the taskbar when maximized
            let scale = window.scale_factor().unwrap_or(1.0);
            let win_size = window
                .inner_size()
                .unwrap_or(tauri::PhysicalSize::new(1920, 1080));
            let (w, h) = (
                win_size.width as f64 / scale,
                win_size.height as f64 / scale,
            );
            let content_w = w - SIDEBAR_W;

            // Sidebar
            window.add_child(
                WebviewBuilder::new("sidebar", WebviewUrl::App("index.html".into()))
                    .data_directory(shell_webview_data_dir())
                    .auto_resize(),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(SIDEBAR_W, h),
            )?;

            // Service webviews are no longer preloaded here: the sidebar asks
            // for WhatsApp + Messenger via preload_services once it knows
            // which tabs the user has switched off.

            // URL bar webview (between sidebar and content)
            window.add_child(
                WebviewBuilder::new("urlbar", WebviewUrl::App("urlbar.html".into()))
                    .data_directory(shell_webview_data_dir())
                    .auto_resize(),
                LogicalPosition::new(SIDEBAR_W, 0.0),
                LogicalSize::new(content_w, URLBAR_H),
            )?;

            // Tray icon with embedded PNG
            let icon = Image::from_bytes(include_bytes!("../icons/icon.png"))
                .expect("failed to load tray icon");

            let show = MenuItemBuilder::with_id("show", "Show Tabburrito").build(app)?;
            let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let menu = MenuBuilder::new(app)
                .item(&show)
                .separator()
                .item(&quit)
                .build()?;

            let _tray = TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .menu(&menu)
                .tooltip("Tabburrito")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::DoubleClick { .. } = event {
                        if let Some(w) = tray.app_handle().get_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Tabburrito");
}

mod updates;

#[cfg(test)]
mod tests;
