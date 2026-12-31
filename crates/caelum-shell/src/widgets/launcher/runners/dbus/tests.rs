//! A fake `org.kde.krunner1` service on the tests' private bus (no
//! service directories: nothing real can be activated or reached).

use super::*;
use crate::widgets::system_tray::volume::services::private_bus::shared;
use std::time::Duration;

struct Fake {
    log: Arc<Mutex<Vec<String>>>,
    tag: &'static str,
}

#[zbus::interface(name = "org.kde.krunner1")]
impl Fake {
    async fn actions(&self) -> Vec<RemoteAction> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} Actions", self.tag));
        vec![
            (
                "open".into(),
                "Open Containing Folder".into(),
                "document-open-folder".into(),
            ),
            ("other".into(), "Other".into(), "x".into()),
        ]
    }

    #[zbus(name = "Match")]
    async fn match_(&self, q: String) -> Vec<RemoteMatch> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} Match {q}", self.tag));
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "subtext".into(),
            Value::from("~/Documents").try_into().unwrap(),
        );
        props.insert(
            "category".into(),
            Value::from("Documents").try_into().unwrap(),
        );
        props.insert(
            "actions".into(),
            Value::from(vec!["open"]).try_into().unwrap(),
        );
        if q == "pic" {
            // 2x2 RGB with a padded stride: red, green / blue, white.
            let px = vec![255u8, 0, 0, 0, 255, 0, 9, 9, 0, 0, 255, 255, 255, 255, 9, 9];
            let data = (2i32, 2i32, 8i32, false, 8i32, 3i32, px);
            props.insert("icon-data".into(), Value::from(data).try_into().unwrap());
            props.insert("multiline".into(), Value::from(true).try_into().unwrap());
        }
        vec![(
            format!("file:///{}/{q}.txt", self.tag),
            format!("{q}.txt"),
            "text-plain".into(),
            70,
            0.75,
            props,
        )]
    }

    async fn set_activation_token(&self, token: String) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} SetActivationToken {token}", self.tag));
    }

    async fn run(&self, id: String, action: String) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} Run {id} {action}", self.tag));
    }

    async fn teardown(&self) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} Teardown", self.tag));
    }
}

fn serve(name: &str, tag: &'static str, log: Arc<Mutex<Vec<String>>>) -> zbus::Connection {
    async_io::block_on(async {
        zbus::connection::Builder::address(shared())
            .unwrap()
            .name(name.to_owned())
            .unwrap()
            .serve_at("/runner", Fake { log, tag })
            .unwrap()
            .build()
            .await
            .unwrap()
    })
}

fn wait(log: &Arc<Mutex<Vec<String>>>, line: &str) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !log.lock().unwrap().iter().any(|l| l == line) {
        assert!(
            std::time::Instant::now() < end,
            "no {line:?} in {:?}",
            log.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn match_actions_run_and_teardown() {
    shared();
    let log = Arc::new(Mutex::new(Vec::new()));
    let _a = serve("org.caelum.TestRunner.A", "a", log.clone());
    let _b = serve("org.caelum.TestRunner.B", "b", log.clone());
    let desktop = "[Desktop Entry]\nName=File Search\nX-KDE-PluginInfo-EnabledByDefault=true\nX-Plasma-API=DBus\n\
        X-Plasma-DBusRunner-Service=org.caelum.TestRunner.*\nX-Plasma-DBusRunner-Path=/runner\nX-Plasma-Request-Actions-Once=true\n\
        X-Plasma-Runner-Min-Letter-Count=2\nX-Plasma-Runner-Unique-Results=true\nX-Plasma-Runner-Weak-Results=true\n";
    let r = parse(desktop, 900).expect("enabled runner");
    assert!(r.info.unique && r.info.weak && r.actions_once && !r.api2);
    assert!(
        parse(
            &desktop.replace("EnabledByDefault=true", "EnabledByDefault=false"),
            901
        )
        .is_none()
    );
    let runners: &'static [Runner] = Box::leak(vec![r].into_boxed_slice());

    let ask = |q: &str| {
        let got = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let g = got.clone();
        let asked = query_in(
            runners,
            q,
            move |m| g.lock().unwrap().extend(m),
            move || tx.send(()).unwrap(),
        );
        rx.recv_timeout(Duration::from_secs(5)).expect("done");
        let mut v = got.lock().unwrap().clone();
        v.sort_by(|a: &Match, b: &Match| a.id.cmp(&b.id));
        (asked, v)
    };
    // Below the minimum letter count nothing is asked.
    let (asked, v) = ask("x");
    assert!(!asked && v.is_empty());

    let (asked, v) = ask("notes");
    assert!(asked);
    assert_eq!(v.len(), 2, "one match from each service of the wildcard");
    let m = &v[0];
    assert_eq!(
        (m.id.as_str(), m.text.as_str(), m.subtext.as_str()),
        ("file:///a/notes.txt", "notes.txt", "~/Documents")
    );
    assert_eq!(
        (m.category(), m.category_relevance, m.relevance),
        ("Documents", 70, 0.75)
    );
    assert_eq!(m.actions.len(), 1, "only the actions the match names");
    assert_eq!(m.actions[0].text, "Open Containing Folder");

    // Actions are asked once per service.
    ask("notes2");
    let n = log
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.ends_with("Actions"))
        .count();
    assert_eq!(n, 2);

    // icon-data replaces the icon name; multiline is the match's.
    let (_, v) = ask("pic");
    let m = &v[0];
    assert!(m.multiline && m.icon.is_empty());
    let img = m.image.as_ref().expect("decoded icon-data");
    assert_eq!(
        (img.width(), img.height(), img.pixels()),
        (
            2,
            2,
            &[0xffff_0000, 0xff00_ff00, 0xff00_00ff, 0xffff_ffff][..]
        )
    );
    let (_, v) = ask("notes");
    let m = &v[0];
    assert!(!m.multiline && m.image.is_none() && m.icon == "text-plain");

    let Run::Remote {
        service,
        path,
        id,
        action,
    } = &m.actions[0].run
    else {
        panic!("not a remote run");
    };
    // Without a compositor there is no token: Run alone.
    run(service, path, id, action.as_deref());
    wait(&log, "a Run file:///a/notes.txt open");
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("SetActivationToken"))
    );
    // With one, SetActivationToken goes first on the same connection.
    let call = RunCall {
        service: service.clone(),
        path: path.clone(),
        id: id.clone(),
        action: String::new(),
    };
    send_run(call, Some("tok-1".into()));
    wait(&log, "a Run file:///a/notes.txt ");
    let l = log.lock().unwrap().clone();
    let at = |line: &str| l.iter().position(|x| x == line).unwrap();
    assert!(at("a SetActivationToken tok-1") < at("a Run file:///a/notes.txt "));
    teardown();
    wait(&log, "a Teardown");
    wait(&log, "b Teardown");
}

#[test]
fn gates() {
    let desktop = "[Desktop Entry]\nName=Numbers\nX-KDE-PluginInfo-EnabledByDefault=yes\nX-Plasma-API=DBus\n\
        X-Plasma-DBusRunner-Service=org.caelum.Numbers\nX-Plasma-Runner-Match-Regex=^\\d\nX-Plasma-Runner-Min-Letter-Count=2\n\
        X-Plasma-Runner-Unique-Results=Off\n";
    let r = parse(desktop, 900).expect("KConfig reads yes as true");
    assert_eq!(r.path, "/runner");
    assert!(!r.info.unique);
    // The unknown escape keeps the pattern as written.
    assert!(r.gate.passes("12") && r.gate.passes("1x"));
    assert!(!r.gate.passes("x1") && !r.gate.passes("1"));
    assert!(parse(&desktop.replace("=yes", "=0"), 901).is_none());

    let val = |v: Value| -> OwnedValue { v.try_into().unwrap() };
    // Keys in QVariantMap order: TriggerWords overrides MatchRegex and
    // MinLetterCount; the shortest word is the minimum.
    let mut c = HashMap::new();
    c.insert("MinLetterCount".to_owned(), val(Value::from(5i32)));
    c.insert("MatchRegex".to_owned(), val(Value::from("^zz")));
    c.insert(
        "TriggerWords".to_owned(),
        val(Value::from(vec!["ab", "c."])),
    );
    let mut g = Gate::default();
    g.configure(&c);
    assert_eq!(g.min_letters, 2);
    assert!(g.passes("abz") && g.passes("zc.") && !g.passes("zcx") && !g.passes("zab"));
    // Without trigger words the expression and the count stand.
    c.remove("TriggerWords");
    let mut g = Gate::default();
    g.configure(&c);
    assert!(g.passes("zzzzz") && !g.passes("zzzz") && !g.passes("azzzz"));
    // An empty list: no minimum and "^", which every query passes; an
    // empty word is replaced by the next one's length.
    let mut g = Gate::default();
    let words = |w: Vec<&str>| HashMap::from([("TriggerWords".to_owned(), val(Value::from(w)))]);
    g.configure(&words(vec![]));
    assert!(g.min_letters == 0 && g.passes(""));
    g.configure(&words(vec!["", "abc"]));
    assert_eq!(g.min_letters, 3);
    g.configure(&words(vec!["abc", ""]));
    assert_eq!(g.min_letters, 0);
    // An invalid expression is no check.
    let mut g = Gate::default();
    g.configure(&HashMap::from([(
        "MatchRegex".to_owned(),
        val(Value::from("(")),
    )]));
    assert!(g.regex.is_none() && g.passes("anything"));
}

#[test]
fn icon_data() {
    let dec = |v: Value| image(Some(&v.try_into().unwrap()));
    // RGBA keeps straight alpha (premultiplied for drawing).
    let img = dec(Value::from((
        1i32,
        1i32,
        4i32,
        true,
        8i32,
        4i32,
        vec![255u8, 0, 0, 128],
    )))
    .unwrap();
    assert_eq!(img.pixels(), [0x8080_0000]);
    // Short data: the missing row stays transparent.
    let img = dec(Value::from((
        1i32,
        2i32,
        3i32,
        false,
        8i32,
        3i32,
        vec![1u8, 2, 3],
    )))
    .unwrap();
    assert_eq!(img.pixels(), [0xff01_0203, 0]);
    for bad in [
        (0i32, 1i32, 3i32, false, 8i32, 3i32, vec![0u8; 3]),
        (2048, 1, 6144, false, 8, 3, vec![0; 6144]),
        (1, 1, 0, false, 8, 3, vec![0; 3]),
        (1, 1, 6, false, 16, 3, vec![0; 6]),
        (1, 1, 2, false, 8, 2, vec![0; 2]),
    ] {
        assert!(dec(Value::from(bad)).is_none());
    }
    assert!(dec(Value::from("not an image")).is_none());
}

/// What the Help Runner reads: KWin's Windows file, with escaped commas
/// inside a description and one description per syntax.
#[test]
fn syntaxes_for_the_help() {
    let desktop = "[Desktop Entry]\nName=Windows\nComment=List windows and desktops and switch them\n\
                   Icon=preferences-system-windows\nX-KDE-PluginInfo-Name=windows\n\
                   X-KDE-PluginInfo-EnabledByDefault=true\nX-Plasma-API=DBus\n\
                   X-Plasma-DBusRunner-Service=org.kde.KWin\nX-Plasma-DBusRunner-Path=/WindowsRunner\n\
                   X-Plasma-Runner-Syntaxes=:q:,window\n\
                   X-Plasma-Runner-Syntax-Descriptions=keywords: activate\\\\, close\\\\, min(imize).,\
                   Lists all windows and allows to activate them.\n";
    let r = parse(desktop, 900).expect("enabled runner");
    assert_eq!(
        (r.help.id.as_str(), r.help.name.as_str()),
        ("windows", "Windows")
    );
    assert_eq!(
        r.help.description,
        "List windows and desktops and switch them"
    );
    assert_eq!(r.help.syntaxes.len(), 2);
    assert_eq!(
        r.help.syntaxes[0].description,
        "keywords: activate, close, min(imize)."
    );
    assert_eq!(r.help.syntaxes[1].queries, ["window"]);
    assert!(!r.help.config && !r.help.show_description);
}
