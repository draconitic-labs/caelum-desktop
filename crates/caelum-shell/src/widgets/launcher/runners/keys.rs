//! Global Shortcuts (plasma-desktop 6.8.4 `runners/keys/keysrunner.cpp`,
//! over the Shortcuts page's models `kcms/keys/{globalaccelmodel,
//! basemodel,filteredmodel}.cpp`): the actions `org.kde.kglobalaccel` knows
//! (caelum-kglobalaccel in a Caelum session) whose name, component name or
//! keys contain the query, as "Action - Component" with the keys as
//! subtext. Running one invokes it (`invokeShortcut`).
//!
//! The runner loads its model once and again after shortcuts change; this
//! one loads off the UI thread each time the launcher opens. A query
//! before the first load finds nothing, as in the runner.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::{Match, Run, RunnerInfo, cr, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::KEYS,
    name: "Global Shortcuts",
    unique: false,
    weak: false,
};

/// An action as the model shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Action {
    pub id: String,
    /// The display role: the friendly name, else the id; a command
    /// shortcut's command line.
    pub name: String,
    /// Active and default keys as `QKeySequence::NativeText`.
    pub active: Vec<String>,
    pub defaults: Vec<String>,
}

/// A component as the model shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Component {
    pub id: String,
    /// The display role.
    pub name: String,
    pub icon: String,
    pub actions: Vec<Action>,
}

/// Shortcuts Desktop Sessions and Power already offer.
const IGNORED: [(&str, &[&str]); 2] = [
    (
        "org_kde_powerdevil",
        &["Hibernate", "PowerDown", "PowerOff", "Sleep"],
    ),
    (
        "ksmserver",
        &[
            "Lock Session",
            "LogOut",
            "Log Out Without Confirmation",
            "Reboot",
            "Reboot Without Confirmation",
            "Shut Down",
            "Halt Without Confirmation",
        ],
    ),
];

/// `Qt::CaseInsensitive`: characters compared case-folded one by one.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// `KeysRunner::match` over `FilteredShortcutsModel` (launch actions
/// hidden): an action shows when its name, its component's name, or one
/// of its active or default keys contains the query.
pub fn run(list: &[Component], term: &str, out: &mut Vec<Match>) {
    let t = fold(term);
    let has = |s: &str| fold(s).contains(&t);
    for c in list {
        // Kickoff runs in plasmashell, whose own shortcuts are left out.
        if c.id == "plasmashell" {
            continue;
        }
        let in_component = has(&c.name);
        let ignored = IGNORED
            .iter()
            .find(|(id, _)| *id == c.id)
            .map_or(&[][..], |(_, a)| *a);
        for a in &c.actions {
            if a.id == "_launch" || a.name.is_empty() || ignored.contains(&a.id.as_str()) {
                continue;
            }
            if !(in_component || has(&a.name) || a.active.iter().chain(&a.defaults).any(|k| has(k)))
            {
                continue;
            }
            let keys = if a.active.is_empty() {
                &a.defaults
            } else {
                &a.active
            };
            out.push(Match {
                info: &INFO,
                id: String::new(),
                text: format!("{} - {}", a.name, c.name),
                subtext: keys.join(", "),
                icon: c.icon.clone(),
                category: String::new(),
                category_relevance: cr::MODERATE,
                relevance: 0.7,
                run: Run::Shortcut {
                    component: c.id.clone(),
                    action: a.id.clone(),
                },
                actions: Vec::new(),
                app: None,
                multiline: false,
                image: None,
            });
        }
    }
}

/// The last list loaded.
static LIST: Mutex<Option<Arc<Vec<Component>>>> = Mutex::new(None);

pub fn list() -> Arc<Vec<Component>> {
    LIST.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Loads the list on the bus thread. `apps`: the applications' names and
/// icons, for components named like an application.
pub fn reload(apps: Vec<(String, String)>) {
    crate::bus::spawn(async move {
        let list = load(&apps).await;
        *LIST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(list));
    })
    .detach();
}

const SERVICE: &str = "org.kde.kglobalaccel";

/// `KGlobalShortcutInfo` on the bus: unique, friendly, component unique,
/// component friendly, context unique, context friendly, keys, default
/// keys (the first key of each sequence).
pub type Info = (
    String,
    String,
    String,
    String,
    String,
    String,
    Vec<i32>,
    Vec<i32>,
);

/// `GlobalAccelModel::load`: `allComponents`, then each component's
/// `allShortcutInfos`; components without shortcuts are left out.
async fn load(apps: &[(String, String)]) -> Vec<Component> {
    let Ok(conn) = crate::bus::connection(crate::bus::Bus::Session).await else {
        return Vec::new();
    };
    let call = |path: String, iface: &'static str, method: &'static str| {
        let conn = conn.clone();
        async move {
            let reply = conn
                .call_method(Some(SERVICE), path.as_str(), Some(iface), method, &())
                .await
                .ok()?;
            Some(reply.body())
        }
    };
    let Some(body) = call(
        "/kglobalaccel".into(),
        "org.kde.KGlobalAccel",
        "allComponents",
    )
    .await
    else {
        return Vec::new();
    };
    let paths: Vec<zbus::zvariant::OwnedObjectPath> = body.deserialize().unwrap_or_default();
    let dirs = Dirs::new();
    let mut out = Vec::new();
    for p in paths {
        let Some(body) = call(
            p.to_string(),
            "org.kde.kglobalaccel.Component",
            "allShortcutInfos",
        )
        .await
        else {
            continue;
        };
        let infos: Vec<Info> = body.deserialize().unwrap_or_default();
        if let Some(c) = component(&infos, &dirs, apps) {
            out.push(c);
        }
    }
    out
}

/// Where desktop files are looked up.
pub struct Dirs {
    /// `QStandardPaths::ApplicationsLocation`.
    pub applications: Vec<PathBuf>,
    /// `GenericDataLocation`.
    pub data: Vec<PathBuf>,
}

impl Dirs {
    fn new() -> Dirs {
        let applications = crate::apps::application_dirs();
        let data = applications
            .iter()
            .filter_map(|d| d.parent().map(PathBuf::from))
            .collect();
        Dirs { applications, data }
    }
}

/// A desktop file's `[Desktop Entry]` as KConfig reads it (the last of a
/// repeated key wins), from the first directory that has `name`.
fn desktop_entry(dirs: &[PathBuf], name: &str) -> Option<HashMap<String, String>> {
    if name.is_empty() || name.contains("..") {
        return None;
    }
    let text = dirs
        .iter()
        .find_map(|d| std::fs::read_to_string(d.join(name)).ok())?;
    let mut group = HashMap::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
        } else if inside && let Some((k, v)) = line.split_once('=') {
            group.insert(k.trim().to_owned(), super::kconfig_unescape(v.trim()));
        }
    }
    Some(group)
}

fn is_command(g: &HashMap<String, String>) -> bool {
    super::kconfig_bool(
        g.get("X-KDE-GlobalAccel-CommandShortcut")
            .map(String::as_str),
        false,
    )
}

/// `GlobalAccelModel::loadComponent` with `BaseModel`'s display roles.
pub fn component(infos: &[Info], dirs: &Dirs, apps: &[(String, String)]) -> Option<Component> {
    let first = infos.first()?;
    let (unique, friendly) = (&first.2, &first.3);

    // The component's icon: its application by storage id (the file, or
    // `<name>.desktop`), a file in `kglobalaccel/`, or an application
    // with its name.
    let stem = unique
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_end_matches(".desktop");
    let service = desktop_entry(&dirs.applications, unique)
        .or_else(|| desktop_entry(&dirs.applications, &format!("{stem}.desktop")))
        .or_else(|| {
            let local: Vec<PathBuf> = dirs.data.iter().map(|d| d.join("kglobalaccel")).collect();
            unique
                .ends_with(".desktop")
                .then(|| desktop_entry(&local, unique))
                .flatten()
        })
        .map(|g| (g.get("Icon").cloned().unwrap_or_default(), is_command(&g)))
        .or_else(|| {
            apps.iter()
                .find(|(name, _)| name == unique || name == friendly)
                .map(|(_, icon)| (icon.clone(), false))
        });
    let hard_coded = [
        ("ActivityManager", "preferences-desktop-activities"),
        ("KDE Keyboard Layout Switcher", "input-keyboard"),
        ("org_kde_powerdevil", "preferences-system-power-management"),
        ("wacomtablet", "preferences-desktop-tablet"),
    ];
    let icon = match &service {
        Some((icon, _)) if !icon.is_empty() => icon.clone(),
        _ => match hard_coded.iter().find(|(c, _)| c == unique) {
            Some((_, icon)) => (*icon).to_owned(),
            None if service.as_ref().is_some_and(|(_, command)| *command) => {
                "system-run".to_owned()
            }
            None => unique.clone(),
        },
    };

    // A command shortcut shows its desktop file's name and command line.
    let command = desktop_entry(&dirs.applications, unique).filter(is_command);
    let name = match &command {
        Some(g) => g.get("Name").cloned().unwrap_or_default(),
        None if unique == "kwin" => "Window Management".to_owned(),
        None if unique == "plasmashell" => "Plasma Workspace".to_owned(),
        None => friendly.clone(),
    };
    let keys = |codes: &[i32]| -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for &c in codes {
            if let Some(k) = caelum_kglobalaccel::qtkeys::to_portable(&[c as u32])
                && !v.contains(&k)
            {
                v.push(k);
            }
        }
        v
    };
    let actions = infos
        .iter()
        .map(|i| Action {
            id: i.0.clone(),
            name: match &command {
                Some(g) => g
                    .get("Exec")
                    .map(|e| e.replace("%%", "%"))
                    .unwrap_or_default(),
                None if i.0 == "_launch" => "Launch".to_owned(),
                None if i.1.is_empty() => i.0.clone(),
                None => i.1.clone(),
            },
            active: keys(&i.6),
            defaults: keys(&i.7),
        })
        .collect();
    Some(Component {
        id: unique.clone(),
        name,
        icon,
        actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const META: i32 = 0x1000_0000;
    const CTRL: i32 = 0x0400_0000;
    const KEY_D: i32 = 0x44;
    const KEY_ESCAPE: i32 = 0x0100_0000;

    fn info(
        action: &str,
        friendly: &str,
        component: &str,
        component_friendly: &str,
        keys: Vec<i32>,
        defaults: Vec<i32>,
    ) -> Info {
        (
            action.into(),
            friendly.into(),
            component.into(),
            component_friendly.into(),
            "default".into(),
            String::new(),
            keys,
            defaults,
        )
    }

    fn no_dirs() -> Dirs {
        Dirs {
            applications: Vec::new(),
            data: Vec::new(),
        }
    }

    fn list() -> Vec<Component> {
        let dirs = no_dirs();
        let apps = [("Krusader".to_owned(), "krusader".to_owned())];
        [
            vec![
                info(
                    "Show Desktop",
                    "Peek at Desktop",
                    "kwin",
                    "KWin",
                    vec![META | KEY_D],
                    vec![META | KEY_D],
                ),
                info(
                    "Kill Window",
                    "Kill Window",
                    "kwin",
                    "KWin",
                    vec![META | CTRL | KEY_ESCAPE],
                    vec![],
                ),
                info("Expose", "", "kwin", "KWin", vec![], vec![CTRL | 0x39]),
            ],
            vec![
                info(
                    "Sleep",
                    "Suspend",
                    "org_kde_powerdevil",
                    "Power Management",
                    vec![],
                    vec![],
                ),
                info(
                    "Toggle Keyboard Backlight",
                    "Toggle Keyboard Backlight",
                    "org_kde_powerdevil",
                    "Power Management",
                    vec![],
                    vec![],
                ),
            ],
            vec![info(
                "activate launcher",
                "Activate Application Launcher",
                "plasmashell",
                "plasmashell",
                vec![META],
                vec![META],
            )],
            vec![info(
                "_launch",
                "Krusader",
                "krusader",
                "Krusader",
                vec![],
                vec![],
            )],
        ]
        .iter()
        .filter_map(|i| component(i, &dirs, &apps))
        .collect()
    }

    fn texts(term: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        run(&list(), term, &mut out);
        out.into_iter().map(|m| (m.text, m.subtext)).collect()
    }

    #[test]
    fn components_as_the_shortcuts_page_shows_them() {
        let l = list();
        assert_eq!(l[0].name, "Window Management");
        assert_eq!(
            l[0].icon, "kwin",
            "no application: the component's own name"
        );
        assert_eq!(l[0].actions[2].name, "Expose", "no friendly name: the id");
        assert_eq!(l[0].actions[0].active, ["Meta+D"]);
        assert_eq!(l[0].actions[1].active, ["Meta+Ctrl+Esc"]);
        assert_eq!(l[1].icon, "preferences-system-power-management");
        assert_eq!(
            l[3].icon, "krusader",
            "an application with the component's name"
        );
    }

    #[test]
    fn matches_name_component_or_keys() {
        assert_eq!(
            texts("peek"),
            [(
                "Peek at Desktop - Window Management".to_owned(),
                "Meta+D".to_owned()
            )]
        );
        // The component's name lists all of its actions.
        assert_eq!(texts("window manag").len(), 3);
        // Keys: active, else default.
        assert_eq!(
            texts("ctrl+9"),
            [("Expose - Window Management".to_owned(), "Ctrl+9".to_owned())]
        );
        assert_eq!(texts("esc")[0].0, "Kill Window - Window Management");
        // Power's Sleep is Power's runner's; plasmashell is Kickoff's own;
        // launch actions are hidden.
        assert_eq!(
            texts("power"),
            [(
                "Toggle Keyboard Backlight - Power Management".to_owned(),
                String::new()
            )]
        );
        assert!(texts("launcher").is_empty());
        assert!(texts("krusader").is_empty());
    }

    #[test]
    fn running_invokes_the_shortcut() {
        let mut out = Vec::new();
        run(&list(), "peek", &mut out);
        assert_eq!(
            out[0].run,
            Run::Shortcut {
                component: "kwin".into(),
                action: "Show Desktop".into()
            }
        );
        assert_eq!(
            (
                out[0].category_relevance,
                out[0].relevance,
                out[0].category()
            ),
            (50, 0.7, "Global Shortcuts")
        );
    }

    #[test]
    fn command_shortcuts_show_the_command() {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".cache/caelum-shell-tests/keys-test");
        let apps = base.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("net.local.backup.desktop"),
            "[Desktop Entry]\nType=Application\nName=Backup\nExec=rsync -a %%x ~/a ~/b\nIcon=\nX-KDE-GlobalAccel-CommandShortcut=true\n",
        )
        .unwrap();
        let dirs = Dirs {
            applications: vec![apps],
            data: vec![base],
        };
        let c = component(
            &[info(
                "_launch",
                "Backup",
                "net.local.backup.desktop",
                "Backup",
                vec![],
                vec![],
            )],
            &dirs,
            &[],
        )
        .unwrap();
        assert_eq!((c.name.as_str(), c.icon.as_str()), ("Backup", "system-run"));
        assert_eq!(c.actions[0].name, "rsync -a %x ~/a ~/b");
    }
}
