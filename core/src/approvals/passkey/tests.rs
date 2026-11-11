//! The passkey verifier against a software authenticator (real keys, real
//! signatures): registration and assertion, and each check refusing.

use super::soft::{Alg, SoftAuthenticator};
use super::*;

const ORIGIN: &str = "https://dash.example.test";
const RP: &str = "dash.example.test";

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    rp: RelyingParty,
    ch: Challenges,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("cfg/operator-passkeys"));
    Fixture { store, rp: RelyingParty::new(RP, ORIGIN).unwrap(), ch: Challenges::new(), _dir: dir }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

impl Fixture {
    fn reg_options(&self) -> serde_json::Value {
        let c = self.ch.issue(Ceremony::Register).unwrap();
        serde_json::to_value(creation_options(&self.rp, &self.store.read().unwrap(), &c)).unwrap()
    }

    fn get_options(&self) -> serde_json::Value {
        let c = self.ch.issue(Ceremony::Assert).unwrap();
        serde_json::to_value(request_options(&self.rp, &self.store.read().unwrap(), &c)).unwrap()
    }

    fn register(&self, a: &mut SoftAuthenticator) -> Result<Credential> {
        let code = start_enrollment(&self.store, now()).unwrap();
        let opts = self.reg_options();
        let r = a.register(ORIGIN, &opts);
        finish_registration(&self.rp, &self.store, &self.ch, &code, &r, "laptop", now())
    }

    fn assert(&self, a: &mut SoftAuthenticator) -> Result<Credential> {
        let opts = self.get_options();
        let r = a.assert(ORIGIN, &opts);
        finish_assertion(&self.rp, &self.store, &self.ch, &r)
    }
}

#[test]
fn registers_and_asserts_with_es256_and_ed25519() {
    for alg in [Alg::Es256, Alg::Ed25519] {
        let f = fixture();
        let mut a = SoftAuthenticator::new(alg, RP);
        let c = f.register(&mut a).unwrap();
        assert_eq!(c.label, "laptop");
        assert_eq!(c.rp_id, RP);
        let file = f.store.read().unwrap();
        assert_eq!(file.credentials.len(), 1);
        assert!(file.enrollment.is_none(), "the enrollment is used up");
        // The options list the passkey for the browser.
        let opts = f.get_options();
        assert_eq!(opts["allowCredentials"][0]["id"], c.id);
        assert_eq!(opts["userVerification"], "required");
        assert_eq!(opts["rpId"], RP);
        // Three assertions in a row, the counter growing.
        for n in 1..=3 {
            let used = f.assert(&mut a).unwrap();
            assert_eq!(used.sign_count, n);
        }
        assert!(f.store.read().unwrap().credentials[0].last_used_at.is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&f.store.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}

#[test]
fn a_passkey_with_a_zero_counter_keeps_working_and_a_regressed_counter_is_refused() {
    let f = fixture();
    let mut synced = SoftAuthenticator::new(Alg::Es256, RP);
    synced.counting = false;
    f.register(&mut synced).unwrap();
    f.assert(&mut synced).unwrap();
    f.assert(&mut synced).unwrap();

    let f = fixture();
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    f.register(&mut a).unwrap();
    f.assert(&mut a).unwrap();
    f.assert(&mut a).unwrap(); // counter 2
    // A copy of the key that has signed less (counter 1 again).
    a.sign_count = 0;
    let err = f.assert(&mut a).unwrap_err();
    let reg = err.downcast_ref::<CounterRegressed>().expect("a counter error");
    assert_eq!((reg.stored, reg.received), (2, 1));
    assert_eq!(f.store.read().unwrap().credentials[0].sign_count, 2, "the stored counter is unchanged");
    // The same counter again is refused too.
    a.sign_count = 1;
    assert!(f.assert(&mut a).unwrap_err().downcast_ref::<CounterRegressed>().is_some());
    // A counter that dropped to zero after counting is refused.
    a.counting = false;
    a.sign_count = 0;
    assert!(f.assert(&mut a).unwrap_err().downcast_ref::<CounterRegressed>().is_some());
}

#[test]
fn registration_needs_the_terminals_enrollment_code() {
    let f = fixture();
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    // No enrollment open.
    let opts = f.reg_options();
    let r = a.register(ORIGIN, &opts);
    assert!(finish_registration(&f.rp, &f.store, &f.ch, "AAAA-BBBB", &r, "x", now()).unwrap_err().to_string().contains("no passkey enrollment"));
    // A wrong code, then the right one (dashes and case do not matter).
    let code = start_enrollment(&f.store, now()).unwrap();
    assert!(verify_enrollment(&f.store, "WRONG-CODE", now()).is_err());
    assert_eq!(f.store.read().unwrap().enrollment.as_ref().unwrap().failures, 1);
    verify_enrollment(&f.store, &code.to_lowercase().replace('-', ""), now()).unwrap();
    let opts = f.reg_options();
    let r = a.register(ORIGIN, &opts);
    finish_registration(&f.rp, &f.store, &f.ch, &code, &r, "x", now()).unwrap();
    // The code is single use.
    let mut b = SoftAuthenticator::new(Alg::Es256, RP);
    let opts = f.reg_options();
    let r = b.register(ORIGIN, &opts);
    assert!(finish_registration(&f.rp, &f.store, &f.ch, &code, &r, "x", now()).is_err());
    assert_eq!(f.store.read().unwrap().credentials.len(), 1);
}

#[test]
fn an_enrollment_expires_and_five_wrong_codes_cancel_it() {
    let f = fixture();
    let code = start_enrollment(&f.store, now()).unwrap();
    assert!(verify_enrollment(&f.store, &code, now() + ENROLL_MINUTES * 60 + 1).unwrap_err().to_string().contains("expired"));
    assert!(f.store.read().unwrap().enrollment.is_none());

    let code = start_enrollment(&f.store, now()).unwrap();
    for _ in 0..ENROLL_MAX_FAILURES {
        assert!(verify_enrollment(&f.store, "ZZZZ", now()).is_err());
    }
    assert!(f.store.read().unwrap().enrollment.is_none());
    assert!(verify_enrollment(&f.store, &code, now()).is_err(), "the right code no longer works");
}

#[test]
fn each_check_of_an_assertion_refuses() {
    let f = fixture();
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    f.register(&mut a).unwrap();

    let refuse = |mutate: &dyn Fn(&mut SoftAuthenticator, &serde_json::Value) -> AssertionResponse, why: &str| {
        let opts = f.get_options();
        // A copy of the registered authenticator (same key, id and counter).
        let mut s = a.clone_key();
        let r = mutate(&mut s, &opts);
        let e = finish_assertion(&f.rp, &f.store, &f.ch, &r).unwrap_err().to_string();
        assert!(e.contains(why), "{why}: got {e}");
    };

    type Make = Box<dyn Fn(&mut SoftAuthenticator, &serde_json::Value) -> AssertionResponse>;
    let wrong = |typ: &'static str, origin: &'static str| -> Make {
        Box::new(move |s, o| s.assert_with(&SoftAuthenticator::client_data(typ, origin, o)))
    };
    refuse(&*wrong("webauthn.create", ORIGIN), "not a webauthn.get");
    refuse(&*wrong("webauthn.get", "https://evil.example.test"), "origin");
    refuse(&*wrong("webauthn.get", "http://dash.example.test"), "origin");
    refuse(
        &|s, o| {
            let mut cd = SoftAuthenticator::client_data("webauthn.get", ORIGIN, o);
            cd["crossOrigin"] = serde_json::json!(true);
            s.assert_with(&cd)
        },
        "cross-origin",
    );
    refuse(
        &|s, _o| {
            let cd = SoftAuthenticator::client_data("webauthn.get", ORIGIN, &serde_json::json!({ "challenge": b64e(&[9; 32]) }));
            s.assert_with(&cd)
        },
        "challenge",
    );
    refuse(
        &|s, o| {
            s.rp_id = "other.example.test".into();
            s.assert(ORIGIN, o)
        },
        "another relying party",
    );
    refuse(
        &|s, o| {
            s.flags = FLAG_UP;
            s.assert(ORIGIN, o)
        },
        "did not verify the user",
    );
    refuse(
        &|s, o| {
            s.flags = FLAG_UV;
            s.assert(ORIGIN, o)
        },
        "user presence",
    );
    refuse(
        &|s, o| {
            let mut r = s.assert(ORIGIN, o);
            let mut sig = B64.decode(&r.signature).unwrap();
            let last = sig.len() - 1;
            sig[last] ^= 1;
            r.signature = b64e(&sig);
            r
        },
        "signature",
    );
    refuse(
        &|s, o| {
            s.user_handle = Some(b64e(b"somebody else"));
            s.assert(ORIGIN, o)
        },
        "another user",
    );
    // Another authenticator's key under its own id: not registered.
    refuse(&|_s, o| SoftAuthenticator::new(Alg::Es256, RP).assert(ORIGIN, o), "not registered");
    // Another key under the registered id: the signature does not verify.
    refuse(
        &|s, o| {
            let mut other = SoftAuthenticator::new(Alg::Es256, RP);
            other.credential_id = s.credential_id.clone();
            other.sign_count = s.sign_count;
            other.assert(ORIGIN, o)
        },
        "signature",
    );
    // Nothing above changed the passkey's counter.
    assert_eq!(f.store.read().unwrap().credentials[0].sign_count, 0);
    // And the real authenticator still works.
    f.assert(&mut a).unwrap();
}

#[test]
fn a_challenge_is_single_use_bound_to_its_ceremony_and_expires() {
    let f = fixture();
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    f.register(&mut a).unwrap();
    let opts = f.get_options();
    let r = a.assert(ORIGIN, &opts);
    finish_assertion(&f.rp, &f.store, &f.ch, &r).unwrap();
    // The same response again (a replay).
    assert!(finish_assertion(&f.rp, &f.store, &f.ch, &r).unwrap_err().to_string().contains("challenge"));
    // A registration challenge used for an assertion.
    let opts = f.reg_options();
    let r = a.assert(ORIGIN, &opts);
    assert!(finish_assertion(&f.rp, &f.store, &f.ch, &r).unwrap_err().to_string().contains("challenge"));
    // An expired challenge.
    let opts = f.get_options();
    f.ch.age_all(CHALLENGE_LIFETIME + Duration::from_secs(1));
    let r = a.assert(ORIGIN, &opts);
    assert!(finish_assertion(&f.rp, &f.store, &f.ch, &r).unwrap_err().to_string().contains("challenge"));
    // Only MAX_CHALLENGES wait: the oldest is dropped.
    let first = f.get_options();
    for _ in 0..MAX_CHALLENGES {
        f.get_options();
    }
    let r = a.assert(ORIGIN, &first);
    assert!(finish_assertion(&f.rp, &f.store, &f.ch, &r).is_err());
}

#[test]
fn each_check_of_a_registration_refuses() {
    let f = fixture();
    let cases: Vec<(Box<dyn Fn(&mut SoftAuthenticator, &serde_json::Value) -> RegistrationResponse>, &str)> = vec![
        (Box::new(|s, o| s.register_with(&SoftAuthenticator::client_data("webauthn.get", ORIGIN, o))), "not a webauthn.create"),
        (Box::new(|s, o| s.register("https://dash.example.test:8443", o)), "origin"),
        (
            Box::new(|s, o| {
                s.rp_id = "example.test".into();
                s.register(ORIGIN, o)
            }),
            "another relying party",
        ),
        (
            Box::new(|s, o| {
                s.flags = FLAG_UP;
                s.register(ORIGIN, o)
            }),
            "did not verify the user",
        ),
        (
            Box::new(|s, o| {
                let mut r = s.register(ORIGIN, o);
                r.id = b64e(b"another id");
                r
            }),
            "does not match",
        ),
    ];
    for (make, why) in cases {
        let code = start_enrollment(&f.store, now()).unwrap();
        let opts = f.reg_options();
        let mut a = SoftAuthenticator::new(Alg::Es256, RP);
        let r = make(&mut a, &opts);
        let e = finish_registration(&f.rp, &f.store, &f.ch, &code, &r, "x", now()).unwrap_err().to_string();
        assert!(e.contains(why), "{why}: got {e}");
        assert!(f.store.read().unwrap().credentials.is_empty());
        assert!(f.store.read().unwrap().enrollment.is_some(), "a refused registration leaves the code open");
    }
    // The same passkey twice.
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    f.register(&mut a).unwrap();
    a.sign_count = 0;
    assert!(f.register(&mut a).unwrap_err().to_string().contains("registered already"));
}

#[test]
fn the_relying_party_comes_from_the_config_or_the_public_url() {
    let mut cfg = crate::config::ApprovalsDashboardConfig::default();
    assert!(RelyingParty::from_config(&cfg).is_err(), "no origin: no passkey");
    fill_from_public_url(&mut cfg, Some("https://Dash.Example.test:8443/some/path"));
    assert_eq!(cfg.passkey_origin, "https://dash.example.test:8443");
    assert_eq!(cfg.passkey_rp_id, "dash.example.test");
    let rp = RelyingParty::from_config(&cfg).unwrap();
    assert_eq!(rp.origin, "https://dash.example.test:8443");

    // nucleus.toml values win over the public URL.
    let mut cfg = crate::config::ApprovalsDashboardConfig {
        passkey_origin: "https://ops.example.test".into(),
        passkey_rp_id: "example.test".into(),
        ..Default::default()
    };
    fill_from_public_url(&mut cfg, Some("https://dash.example.test"));
    assert_eq!(RelyingParty::from_config(&cfg).unwrap(), RelyingParty { id: "example.test".into(), origin: "https://ops.example.test".into() });

    for (id, origin) in [
        ("dash.example.test", "http://dash.example.test"),
        ("other.test", "https://dash.example.test"),
        ("test", "https://dash.example.test"),
        ("ample.test", "https://dash.example.test"),
        ("dash.example.test", "https://dash.example.test/path"),
        ("dash.example.test", "https://user@dash.example.test"),
    ] {
        assert!(RelyingParty::new(id, origin).is_err(), "{id} {origin}");
    }
    assert!(RelyingParty::new("localhost", "http://localhost:5173").is_ok());
}

#[test]
fn the_store_refuses_a_file_others_can_read_and_removes_by_id_or_label() {
    let f = fixture();
    let mut a = SoftAuthenticator::new(Alg::Es256, RP);
    let c = f.register(&mut a).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f.store.path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.store.read().unwrap_err().to_string().contains("chmod 600"));
        std::fs::set_permissions(&f.store.path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(remove(&f.store, "nope").is_err());
    assert_eq!(remove(&f.store, "laptop").unwrap().id, c.id);
    assert!(f.store.read().unwrap().credentials.is_empty());
    // A removed passkey no longer confirms.
    assert!(f.assert(&mut a).unwrap_err().to_string().contains("not registered"));
}
