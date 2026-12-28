use super::*;
use bytes::Bytes;

type Delivered = Arc<Mutex<Vec<(usize, usize)>>>;

/// An engine on a clock of its own. Must run inside a runtime.
struct Harness {
    e: Arc<Engine>,
    now: i64,
    delivered: Delivered,
}

impl Harness {
    fn new(rules: Vec<Rule>) -> Self {
        crate::install_crypto();
        let delivered = Delivered::default();
        let d = delivered.clone();
        let on_change =
            Box::new(move |a: Vec<Alert>, e: Vec<Event>| d.lock().push((a.len(), e.len())));
        let e = Engine::new(Smtp::default(), on_change);
        e.set_rules(rules).unwrap();
        Harness {
            e,
            now: 1_000_000,
            delivered,
        }
    }

    fn see(&self, subj: &str, payload: &str) {
        self.see_on("c", subj, payload);
    }

    fn see_on(&self, conn: &str, subj: &str, payload: &str) {
        let r = Record::new(
            subj.into(),
            Bytes::copy_from_slice(payload.as_bytes()),
            Default::default(),
            "",
            1,
            self.now,
        );
        self.e.observe_at(conn, &r, self.now);
    }

    fn tick(&self) {
        self.e.tick(self.now);
    }

    fn states(&self) -> Vec<String> {
        let show = |a: Alert| format!("{}:{}", a.subject, a.state.as_str());
        self.e.active().into_iter().map(show).collect()
    }

    /// The only active alert.
    fn one(&self) -> Alert {
        let mut active = self.e.active();
        assert_eq!(active.len(), 1, "{active:?}");
        active.remove(0)
    }
}

fn rule(id: &str, pattern: &str) -> Rule {
    Rule {
        id: id.into(),
        name: "hot".into(),
        pattern: pattern.into(),
        enabled: true,
        ..Default::default()
    }
}

fn expr(id: &str, pattern: &str, expr: &str) -> Rule {
    Rule {
        expr: expr.into(),
        ..rule(id, pattern)
    }
}

/// Answers every POST with 200 and keeps the bodies.
async fn hook() -> (String, Arc<Mutex<Vec<String>>>) {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let kept = posts.clone();
    let app =
        axum::Router::new().fallback(move |body: String| async move { kept.lock().push(body) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, posts)
}

async fn wait_for(cond: impl Fn() -> bool) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not met in time");
}

#[tokio::test]
async fn validates_rules() {
    let mut ok = expr("", "plant.>", "payload.temp > 80");
    ok.validate().unwrap();
    assert_eq!(ok.severity, "warning");
    let base = || expr("", "a", "true");
    let bare = || rule("", "a");
    for mut bad in [
        Rule {
            name: "".into(),
            ..base()
        },
        Rule {
            pattern: "".into(),
            ..base()
        },
        Rule {
            pattern: "a b".into(),
            ..base()
        },
        bare(),
        expr("", "a", "payload.temp >"),
        Rule {
            severity: "loud".into(),
            ..base()
        },
        Rule {
            stale_after: -1,
            ..bare()
        },
        Rule {
            webhook: "ftp://x".into(),
            ..base()
        },
        Rule {
            webhook_format: "discord".into(),
            ..base()
        },
        Rule {
            email: "nobody".into(),
            ..base()
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn validates_windows() {
    let base = || rule("", "a");
    let mut ok = Rule {
        window: 60,
        field: "temp".into(),
        above: Some(1.0),
        ..base()
    };
    ok.validate().unwrap();
    assert_eq!(ok.agg, "avg");
    for mut bad in [
        Rule {
            min_count: Some(1),
            ..base()
        },
        Rule {
            min_count: Some(-1),
            window: 60,
            ..base()
        },
        Rule {
            max_count: Some(5),
            min_count: Some(-1),
            window: 60,
            ..base()
        },
        Rule {
            window: 60,
            above: Some(1.0),
            ..base()
        },
        Rule {
            agg: "sum".into(),
            ..ok.clone()
        },
        Rule {
            window: MAX_WINDOW + 1,
            min_count: Some(1),
            ..base()
        },
        Rule {
            unchanged_for: -1,
            ..base()
        },
        Rule {
            window: 60,
            ..base()
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn fires_and_resolves() {
    let mut r = expr("r1", "plant.*.temp", "payload.temp > 80");
    r.severity = "critical".into();
    let mut h = Harness::new(vec![r]);
    h.see("plant.a.temp", r#"{"temp": 70}"#);
    assert!(h.states().is_empty());
    h.now += 1000;
    h.see("plant.a.temp", r#"{"temp": 90}"#);
    h.see("plant.a.humidity", r#"{"temp": 999}"#);
    h.see("other", r#"{"temp": 999}"#);
    let a = h.one();
    assert_eq!(
        (a.subject.as_str(), a.state, a.severity.as_str()),
        ("plant.a.temp", State::Firing, "critical")
    );
    assert!(a.preview.contains("90"));
    h.see("plant.a.temp", r#"{"temp": 10}"#);
    assert_eq!(h.states().len(), 1, "evaluated at most once a second");
    h.now += 1000;
    h.see("plant.a.temp", r#"{"temp": 10}"#);
    assert!(h.states().is_empty());
    let states: Vec<_> = h.e.events(10).iter().map(|e| e.state).collect();
    assert_eq!(states, [State::Resolved, State::Firing]);
}

#[tokio::test]
async fn silence_fires_and_resolves() {
    let mut h = Harness::new(vec![Rule {
        stale_after: 5,
        ..rule("r1", "plant.>")
    }]);
    h.see("plant.a", "1");
    h.see("plant.b", "2");
    h.now += 3000;
    h.see("plant.b", "3");
    h.now += 3000;
    h.tick();
    assert_eq!(h.states(), ["plant.a:stale"]);
    h.see("plant.a", "4");
    h.tick();
    assert!(h.states().is_empty());
    let evs = h.e.events(10);
    assert_eq!(
        (evs.len(), evs[1].state, evs[1].preview.as_str()),
        (2, State::Stale, "1")
    );
}

#[tokio::test]
async fn silence_learns_the_subjects_own_rhythm() {
    let auto = || Rule {
        stale_auto: true,
        ..rule("r1", "plant.>")
    };
    let mut h = Harness::new(vec![auto()]);
    for i in 0..12 {
        h.now += 1000;
        h.see("plant.fast", "1");
        if i == 0 {
            h.see("plant.slow", "1");
        }
    }
    h.tick();
    assert!(h.states().is_empty());
    h.now += 11_000;
    h.tick();
    assert_eq!(h.states(), ["plant.fast:stale"]);

    let mut h = Harness::new(vec![auto()]);
    h.see("plant.new", "1");
    h.now += 1000;
    h.see("plant.new", "1");
    h.now += 600_000;
    h.tick();
    assert!(h.states().is_empty(), "two messages are no rhythm");
}

#[tokio::test]
async fn learned_silence_keeps_the_floor() {
    let r = Rule {
        stale_auto: true,
        stale_after: 300,
        ..rule("r1", "plant.>")
    };
    let mut h = Harness::new(vec![r]);
    for _ in 0..12 {
        h.now += 1000;
        h.see("plant.fast", "1");
    }
    h.now += 60_000;
    h.tick();
    assert!(h.states().is_empty());
    h.now += 300_000;
    h.tick();
    assert_eq!(h.states().len(), 1);
}

#[tokio::test]
async fn webhook_and_rule_changes() {
    let (url, posts) = hook().await;
    let r = Rule {
        webhook: url,
        ..expr("r1", "plant.>", "payload.temp > 80")
    };
    let h = Harness::new(vec![r.clone()]);
    h.see("plant.a", r#"{"temp": 90}"#);
    wait_for(|| posts.lock().len() == 1).await;
    assert!(posts.lock()[0].contains(r#""state":"firing""#));
    h.e.set_rules(vec![Rule {
        enabled: false,
        ..r.clone()
    }])
    .unwrap();
    h.see("plant.a", r#"{"temp": 90}"#);
    assert!(h.states().is_empty());
    assert!(h.e.set_rules(vec![r.clone(), r]).is_err(), "duplicate ids");
}

#[tokio::test]
async fn renaming_keeps_the_state() {
    let r = expr("r", ">", "true");
    let h = Harness::new(vec![r.clone()]);
    h.see("a", "1");
    let renamed = Rule {
        name: "renamed".into(),
        email: "a@b.c".into(),
        ..r
    };
    h.e.set_rules(vec![renamed.clone()]).unwrap();
    assert_eq!(h.states().len(), 1);
    let other = Rule {
        window: 60,
        min_count: Some(1),
        ..renamed
    };
    h.e.set_rules(vec![other]).unwrap();
    assert!(h.states().is_empty());
}

#[tokio::test]
async fn forgets_a_connection() {
    let h = Harness::new(vec![expr("r1", ">", "true")]);
    h.see_on("c1", "a", "1");
    h.see_on("c2", "a", "1");
    assert_eq!(h.states().len(), 2);
    h.e.forget("c1");
    assert_eq!(h.one().conn_id, "c2");
}

#[tokio::test]
async fn flush_delivers_changes_once() {
    let h = Harness::new(vec![expr("r1", ">", "true")]);
    h.see("a", "1");
    h.e.flush();
    h.e.flush();
    assert_eq!(*h.delivered.lock(), [(1, 1), (1, 0)]);
}

#[tokio::test]
async fn counts_too_few_and_too_many() {
    let mut h = Harness::new(vec![
        Rule {
            window: 60,
            min_count: Some(10),
            ..rule("few", "plant.>")
        },
        Rule {
            window: 60,
            max_count: Some(100),
            ..rule("many", "plant.>")
        },
    ]);
    for _ in 0..3 {
        h.now += 3000;
        h.see("plant.a", "1");
    }
    h.tick();
    assert!(h.states().is_empty(), "younger than the window");
    h.now += 60_000;
    h.tick();
    let a = h.one();
    assert!(
        a.state == State::Rate && a.preview.contains("fewer than 10"),
        "{a:?}"
    );
    for _ in 0..12 {
        h.now += 1000;
        h.see("plant.a", "1");
    }
    h.tick();
    assert!(h.states().is_empty());
    for _ in 0..120 {
        h.now += 100;
        h.see("plant.a", "1");
    }
    h.tick();
    let a = h.one();
    assert!(
        a.rule_id == "many" && a.preview.contains("more than 100"),
        "{a:?}"
    );
    h.now += 61_000;
    h.tick();
    assert_eq!(h.one().rule_id, "few");
}

#[tokio::test]
async fn aggregates_over_the_window() {
    let r = Rule {
        window: 60,
        field: "temp".into(),
        agg: "avg".into(),
        above: Some(80.0),
        ..rule("r", "plant.>")
    };
    let mut h = Harness::new(vec![r]);
    for v in [70, 95, 70, 75] {
        h.now += 1000;
        h.see("plant.oven", &format!(r#"{{"temp": {v}}}"#));
    }
    h.tick();
    assert!(h.states().is_empty());
    for _ in 0..6 {
        h.now += 1000;
        h.see("plant.oven", r#"{"temp": 90}"#);
    }
    h.tick();
    let a = h.one();
    assert!(
        a.state == State::Level && a.preview.contains("avg temp 85 over 60 s, above 80"),
        "{a:?}"
    );
    h.now += 1000;
    h.see("plant.oven", r#"{"humidity": 40}"#);
    h.tick();
    h.one();

    let r = Rule {
        window: 60,
        field: "s.t".into(),
        agg: "min".into(),
        below: Some(0.0),
        ..rule("r", ">")
    };
    let mut h = Harness::new(vec![r]);
    for v in [5, -2] {
        h.now += 1000;
        h.see("x", &format!(r#"{{"s": {{"t": {v}}}}}"#));
    }
    h.tick();
    assert!(h.one().preview.contains("min s.t -2 over 60 s, below 0"));
}

#[tokio::test]
async fn reports_a_stuck_value() {
    let r = Rule {
        field: "temp".into(),
        unchanged_for: 30,
        ..rule("r", "plant.>")
    };
    let mut h = Harness::new(vec![r]);
    h.see("plant.a", r#"{"temp": 21.5}"#);
    h.now += 31_000;
    h.tick();
    assert!(h.states().is_empty(), "one message is not stuck");
    h.see("plant.a", r#"{"temp": 21.5}"#);
    h.now += 5000;
    h.tick();
    let a = h.one();
    assert!(
        a.state == State::Stuck && a.preview.contains("temp = 21.5 unchanged for 36 s"),
        "{a:?}"
    );
    h.now += 1000;
    h.see("plant.a", r#"{"temp": 21.6}"#);
    assert!(h.states().is_empty());

    let mut h = Harness::new(vec![Rule {
        unchanged_for: 10,
        ..rule("r", ">")
    }]);
    h.see("x", "same");
    h.now += 6000;
    h.see("x", "same");
    h.now += 6000;
    h.tick();
    assert!(h.one().preview.starts_with("payload unchanged"));
}

/// The alert shows the most recent change, and what is left once that ends.
#[tokio::test]
async fn falls_back_to_the_condition_that_is_left() {
    let r = Rule {
        stale_after: 5,
        unchanged_for: 3,
        ..rule("r", ">")
    };
    let mut h = Harness::new(vec![r]);
    h.see("x", "same");
    h.see("x", "same");
    h.now += 4000;
    h.tick();
    assert_eq!(h.states(), ["x:stuck"]);
    h.now += 2000;
    h.tick();
    assert_eq!(h.states(), ["x:stale"]);
    h.see("x", "same");
    assert_eq!(h.states(), ["x:stuck"]);
    h.see("x", "other");
    assert!(h.states().is_empty());
    assert_eq!(h.e.events(10).len(), 3);
}

#[tokio::test]
async fn a_mute_holds_the_channel_and_sends_afterwards() {
    let (url, posts) = hook().await;
    // Rules are taken over at the real time, so the mute has to outlast it.
    let until = now_ms() + 60_000;
    let r = Rule {
        webhook: url,
        muted_until: until,
        ..expr("r", ">", "payload.temp > 80")
    };
    let mut h = Harness::new(vec![r]);
    h.now = until - 60_000;
    h.see("plant.a", r#"{"temp": 90}"#);
    assert!(h.one().muted && h.e.events(1)[0].muted);
    assert!(posts.lock().is_empty());
    h.now = until + 1000;
    h.tick();
    wait_for(|| h.e.events(10).len() == 2).await;
    assert_eq!(posts.lock().len(), 1);
    assert!(!h.one().muted);
    let ev = &h.e.events(1)[0];
    assert!(!ev.muted && ev.state == State::Firing);
}

#[tokio::test]
async fn maintenance_mutes_the_subjects_it_names() {
    let (url, posts) = hook().await;
    let mut h = Harness::new(vec![Rule {
        webhook: url,
        ..expr("r", ">", "true")
    }]);
    h.now = now_ms();
    let window = Maintenance {
        id: "m1".into(),
        name: "line 1 rebuild".into(),
        from: h.now - 1000,
        to: h.now + 60_000,
        patterns: vec!["plant.line1.>".into()],
    };
    h.e.set_maintenance(vec![window.clone()]).unwrap();
    h.see("plant.line1.oven", "1");
    h.see("plant.line2.oven", "1");
    let muted: Vec<_> =
        h.e.active()
            .into_iter()
            .filter(|a| a.muted)
            .map(|a| a.subject)
            .collect();
    assert_eq!(muted, ["plant.line1.oven"]);
    wait_for(|| posts.lock().len() == 1).await;
    assert!(posts.lock()[0].contains("line2"));
    h.e.set_maintenance(vec![]).unwrap();
    wait_for(|| posts.lock().len() == 2).await;
    for bad in [
        Maintenance {
            id: "".into(),
            ..window.clone()
        },
        Maintenance {
            to: 0,
            ..window.clone()
        },
        Maintenance {
            patterns: vec!["a b".into()],
            ..window
        },
    ] {
        assert!(h.e.set_maintenance(vec![bad]).is_err());
    }
}

#[tokio::test]
async fn acknowledges_until_it_resolves() {
    let mut h = Harness::new(vec![expr("r", ">", "payload.temp > 80")]);
    h.see("a", r#"{"temp": 90}"#);
    let k = h.one().key;
    assert!(h.e.ack(&k, "ann", true));
    assert!(h.one().acked_by == "ann" && h.one().acked_at > 0);
    assert!(h.e.ack(&k, "", false));
    assert!(h.one().acked_by.is_empty() && h.one().acked_at == 0);
    assert!(!h.e.ack("nope", "x", true));
    h.e.ack(&k, "ann", true);
    for t in [70, 90] {
        h.now += 1000;
        h.see("a", &format!(r#"{{"temp": {t}}}"#));
    }
    assert!(
        h.one().acked_by.is_empty(),
        "an ack does not survive a resolve"
    );
}

#[tokio::test]
async fn says_why_no_email_was_sent() {
    let h = Harness::new(vec![Rule {
        email: "ops@example.com".into(),
        ..expr("r", ">", "true")
    }]);
    h.see("a", "1");
    wait_for(|| h.e.events(1).len() == 1).await;
    assert!(
        h.e.events(1)[0]
            .webhook_error
            .contains("email is not configured")
    );
}
