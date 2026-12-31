use super::*;
use crate::widgets::system_tray::volume::services::host::{Host, act, deliver, shot};
use crate::widgets::system_tray::volume::services::private_bus::wait_for;
use std::sync::Mutex;

/// What `nordvpn status` prints (cli/cli_status.go in nordvpn-linux), with
/// the spinner frames the CLI writes while it waits.
const CONNECTED: &str = "\r-\r  \r\r-\r  \rStatus: Connected\nServer: Germany #1234\n\
    Hostname: de1234.nordvpn.com\nIP: 185.0.0.1\nCountry: Germany\nCity: Frankfurt\n\
    Protocol: NordLynx\nPost-quantum VPN: Disabled\n\
    Transfer: 1.25 MiB received, 310.40 KiB sent\nUptime: 3 minutes 7 seconds\n";
const NOTICE: &str = "\r-\r  \r\r-\r  \rA new version of NordVPN is available! Please update the application.\n\
    \r-\r  \r\r-\r  \rStatus: Disconnected\n";
/// Before 3.17: `Current server` and `Current technology`.
const OLD: &str = "Status: Connected\nCurrent server: us5012.nordvpn.com\nCountry: United States\n\
    City: New York\nCurrent technology: OPENVPN\nCurrent protocol: UDP\nUptime: 1 hour\n";

#[test]
fn reads_the_status() {
    let s = cli::parse_status(CONNECTED);
    assert!(s.connected());
    assert_eq!(s.get("Server"), Some("Germany #1234"));
    assert_eq!(
        s.get("Transfer"),
        Some("1.25 MiB received, 310.40 KiB sent")
    );
    assert_eq!(s.country_code().as_deref(), Some("DE"));
    assert_eq!(s.place(), "Germany, Frankfurt");
    assert!(s.message.is_empty());

    let s = cli::parse_status(NOTICE);
    assert_eq!(s.state, "Disconnected");
    assert!(s.message.starts_with("A new version"));

    let s = cli::parse_status(OLD);
    assert_eq!(s.country_code().as_deref(), Some("US"));
    assert_eq!(s.get("Current technology"), Some("OPENVPN"));

    let s = cli::parse_status("\x1b[32mStatus: Connecting\x1b[0m\r\n");
    assert!(s.busy());
}

#[test]
fn reads_lists_and_builds_commands() {
    let columns = "Albania\t\t\tArgentina\nBosnia_And_Herzegovina\tUnited_States\n";
    assert_eq!(
        cli::parse_list(columns),
        [
            "Albania",
            "Argentina",
            "Bosnia and Herzegovina",
            "United States"
        ]
    );
    assert_eq!(
        cli::parse_list("\r-\r  \rAlbania, Argentina, Isle_Of_Man"),
        ["Albania", "Argentina", "Isle of Man"]
    );
    assert_eq!(Target::default().args(), ["connect"]);
    let t = Target {
        country: "United States".into(),
        city: "New York".into(),
        group: String::new(),
    };
    assert_eq!(t.args(), ["connect", "United_States", "New_York"]);
    assert_eq!(t.label(), "United States › New York");
    let g = Target {
        country: "Germany".into(),
        group: "P2P".into(),
        ..Target::default()
    };
    assert_eq!(g.args(), ["connect", "--group", "P2P", "Germany"]);
}

/// The stand-in CLI: what it prints, and the commands it was given.
static OUT: Mutex<&str> = Mutex::new("Status: Disconnected\n");
static RAN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn fake(_bin: &Path, args: &[String]) -> Result<String, String> {
    RAN.lock().unwrap().push(args.join(" "));
    match args[0].as_str() {
        "status" => Ok(OUT.lock().unwrap().to_string()),
        "countries" => Ok("Germany\tUnited_States\nBosnia_And_Herzegovina\n".into()),
        "connect" => {
            Ok("Connecting to Germany #1234\nYou are connected to Germany #1234!\n".into())
        }
        "disconnect" => Ok("You are disconnected from NordVPN.\n".into()),
        _ => Err("unknown".into()),
    }
}

fn ran(cmd: &str) -> usize {
    RAN.lock().unwrap().iter().filter(|c| *c == cmd).count()
}

#[test]
fn reads_only_while_open_or_after_network_changes() {
    let options = Options {
        favorites: vec![Target {
            country: "Germany".into(),
            city: "Berlin".into(),
            group: String::new(),
        }],
        ..Options::default()
    };
    let item = NordVpn::new(options, Some("/fake/nordvpn".into()), fake);
    let (mut h, w) = Host::new(item).headless();
    act(&mut h, |i, cx| i.init(cx));
    wait_for(&mut h, |a| a.item.status.is_some());
    assert_eq!(ran("status"), 1);
    assert_eq!(h.app().item.status(), Status::Active);
    assert_eq!(h.app().item.icon(), Icon::name("network-vpn-disconnected"));

    // A network change: a burst of reads, the first after half a second.
    deliver(&mut h, NvMsg::Network);
    wait_for(&mut h, |_| ran("status") >= 2);

    // The popup: the countries, and a read every second.
    *OUT.lock().unwrap() = CONNECTED;
    act(&mut h, |i, cx| i.activate(cx));
    wait_for(&mut h, |a| {
        a.item.connected() && a.item.countries.len() == 3
    });
    assert_eq!(h.app().item.badge().as_deref(), Some("DE"));
    assert_eq!(h.app().item.icon(), Icon::name("network-vpn"));
    let before = ran("status");
    wait_for(&mut h, |_| ran("status") > before);
    shot(&mut h, w, "nordvpn-popup.png");

    deliver(
        &mut h,
        NvMsg::Connect(Target {
            country: "United States".into(),
            ..Target::default()
        }),
    );
    wait_for(&mut h, |_| ran("connect United_States") == 1);
    act(&mut h, |i, cx| i.secondary_activate(cx));
    wait_for(&mut h, |_| ran("disconnect") == 1);

    // Closed (and the burst from above cancelled): ticks stop reading.
    act(&mut h, |i, _| {
        i.burst += 1;
        i.popup_closed();
    });
    wait_for(&mut h, |a| !a.item.reading);
    let before = ran("status");
    deliver(&mut h, NvMsg::Tick);
    h.settle();
    assert_eq!(ran("status"), before);
    assert!(h.app().item.countries.is_empty());

    // Not installed: hidden, and nothing runs.
    let gone = NordVpn::new(Options::default(), None, fake);
    assert_eq!(gone.status(), Status::Hidden);
}

/// The logo from the installed plasmoid (skipped where it is not installed).
#[test]
fn draws_the_installed_logo() {
    let css = crate::icons::color_stylesheet(&caelum_config::Theme::default());
    let Some((on, off)) = load_logo(&css) else {
        return;
    };
    assert_eq!((on.width(), on.height()), (64, 64));
    let alpha = |i: &Image| i.pixels().iter().map(|p| u64::from(p >> 24)).sum::<u64>();
    assert!(alpha(&on) > 0);
    let percent = alpha(&off) * 100 / alpha(&on);
    assert!((55..=60).contains(&percent), "{percent} %, not about 60 %");
}
