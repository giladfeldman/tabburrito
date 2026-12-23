// Unit tests for main.rs (declared there as `#[cfg(test)] mod tests;`).
use super::*;

// Regression (2026-11-04): the unread count is shown in every notify mode,
// so a messaging tab must never be idle-unloaded (a blank tab freezes it).
#[test]
fn messaging_tabs_always_stay_loaded() {
    for id in ["whatsapp", "messenger"] {
        let svc = service_by_id(id).expect("service exists");
        assert!(tab_stays_loaded(svc), "{id} must stay loaded");
    }
}

#[test]
fn ordinary_tabs_may_unload() {
    let svc = service_by_id("x").expect("service exists");
    assert!(!svc.keep_loaded);
    assert!(!tab_stays_loaded(svc));
}

fn url(s: &str) -> url::Url {
    url::Url::parse(s).expect("test address parses")
}

// Only the kinds of address in EXTERNAL_SCHEMES are opened outside the app.
#[test]
fn only_ordinary_addresses_leave_the_app() {
    for ok in [
        "https://example.com/a?b=c", "http://example.com/", "mailto:a@example.com",
        "tel:+431234", "sms:+431234", "whatsapp://send?text=hi", "geo:47.2,11.4",
    ] {
        assert_eq!(external_target(&url(ok)).as_deref(), Some(ok));
    }
    for bad in [
        "file:///C:/example.txt", "other-kind:x", "javascript:void(0)", "data:text/html,x",
    ] {
        assert_eq!(external_target(&url(bad)), None, "{bad}");
        for svc in SERVICES {
            assert!(
                !matches!(navigation_decision(svc, &url(bad)), NavigationDecision::OpenExternal),
                "{bad} from {}", svc.id
            );
        }
    }
}

#[test]
fn a_redirect_page_is_skipped_only_for_an_ordinary_address() {
    let wrappers = [
        "https://www.linkedin.com/safety/go?url=",
        "https://l.facebook.com/l.php?u=",
        "https://web.whatsapp.com/secure/link?url=",
    ];
    for w in wrappers {
        let good = format!("{w}https%3A%2F%2Fexample.com%2Fpaper");
        assert_eq!(external_target(&url(&good)).as_deref(), Some("https://example.com/paper"));
        for inner in ["other-kind%3Ax", "not-an-address"] {
            let page = format!("{w}{inner}");
            // The redirect page itself opens, in the browser.
            assert_eq!(external_target(&url(&page)).as_deref(), Some(page.as_str()));
        }
    }
}

#[test]
fn addresses_are_passed_on_in_encoded_form() {
    let target = external_target(&url("mailto:a@example.com?subject=a \"b\" c")).unwrap();
    assert!(!target.contains('"') && !target.contains(' '), "{target}");
}

#[test]
fn a_tab_address_is_an_https_page_of_that_service() {
    let svc = service_by_id("linkedin").unwrap();
    assert_eq!(
        service_home_url(svc, "http://www.linkedin.com/feed/").unwrap().as_str(),
        "https://www.linkedin.com/feed/"
    );
    for bad in ["https://example.com/", "data:text/html,x", "about:blank", "blob:https://x/1", "file:///C:/x", "nonsense"] {
        assert!(service_home_url(svc, bad).is_err(), "{bad}");
    }
    for svc in SERVICES {
        assert!(service_home_url(svc, svc.url).is_ok(), "default of {}", svc.id);
    }
}

#[test]
fn a_backup_with_a_foreign_address_is_refused_as_a_whole() {
    let set = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    };
    let good = set(&[("x", "https://x.com/i/lists/1"), ("retired-tab", "https://example.com/")]);
    let checked = checked_service_urls(&good).unwrap();
    assert_eq!(checked.len(), 1);
    assert_eq!(checked["x"], "https://x.com/i/lists/1");
    let bad = set(&[("x", "https://x.com/home"), ("linkedin", "https://example.com/")]);
    assert!(checked_service_urls(&bad).unwrap_err().contains("linkedin"));
}
