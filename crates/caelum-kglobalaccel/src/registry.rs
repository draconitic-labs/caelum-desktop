//! kglobalacceld's registry (`GlobalShortcutsRegistry`, `Component`,
//! `GlobalShortcutContext`, `GlobalShortcut` in KDE's kglobalacceld 6.8),
//! with Caelum's own table projected in:
//!
//! - A shortcut Caelum runs itself (`plasma::caelum_action`) is *Caelum's*:
//!   its keys are those of the `caelum.toml` entries imported from it
//!   (`kde = "component/action"`, R2), setting them edits those entries,
//!   and it is never grabbed: the compositor's own table handles the key.
//!   It counts as present (Caelum is what implements it), and its entry in
//!   `kglobalshortcutsrc` stays as Plasma left it.
//! - Entries without such an origin show under the component `caelum`.
//! - Every other shortcut is the application's: kept, saved and grabbed
//!   as kglobalacceld does; a press reaches the application as the
//!   component's signals (R1: Released pairs every Pressed).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use caelum_config::Action;
use caelum_config::plasma::{ServiceShortcuts, Sources, caelum_action, service_shortcuts};
use caelum_ipc::GlobalGrab;

use crate::ini::{Ini, join_list, split_list};
use crate::qtkeys::{from_caelum, from_portable, normalize, to_caelum, to_caelum_key, to_portable};

/// One key sequence: up to four Qt key codes, normalized.
pub type Seq = Vec<u32>;

/// `KGlobalAccel::SetShortcutFlag`.
pub const SET_PRESENT: u32 = 2;
pub const NO_AUTOLOADING: u32 = 4;
pub const IS_DEFAULT: u32 = 8;

/// The component that shows Caelum's own entries.
pub const CAELUM: &str = "caelum";

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub unique: String,
    pub friendly: String,
    /// The application's keys; for Caelum's shortcuts, what the rc file
    /// held (written back unchanged).
    pub keys: Vec<Seq>,
    pub defaults: Vec<Seq>,
    pub present: bool,
    pub fresh: bool,
    pub serial: u64,
    pub inverse: String,
    /// Caelum runs it itself: the action, and the `kde` origin its
    /// `caelum.toml` entries carry (`None` for the `caelum` component).
    pub caelum: Option<(Action, Option<String>)>,
    /// Came from `kglobalshortcutsrc` (Caelum's are written only then).
    pub stored: bool,
}

#[derive(Clone, Debug)]
pub struct Context {
    pub unique: String,
    pub friendly: String,
    pub shortcuts: Vec<Shortcut>,
}

#[derive(Clone, Debug)]
pub struct Component {
    pub unique: String,
    pub friendly: String,
    /// `default` first.
    pub contexts: Vec<Context>,
    pub current: usize,
    /// A desktop file's launchers (`KServiceActionComponent`).
    pub service: Option<PathBuf>,
}

impl Component {
    fn new(unique: &str, friendly: &str) -> Component {
        Component {
            unique: unique.to_owned(),
            friendly: friendly.to_owned(),
            contexts: vec![Context {
                unique: "default".into(),
                friendly: "Default Context".into(),
                shortcuts: Vec::new(),
            }],
            current: 0,
            service: None,
        }
    }

    pub fn friendly_name(&self) -> &str {
        if self.friendly.is_empty() {
            &self.unique
        } else {
            &self.friendly
        }
    }

    pub fn context(&self, name: &str) -> Option<&Context> {
        self.contexts.iter().find(|c| c.unique == name)
    }

    fn context_index(&mut self, name: &str, friendly: &str) -> usize {
        match self.contexts.iter().position(|c| c.unique == name) {
            Some(i) => i,
            None => {
                self.contexts.push(Context {
                    unique: name.to_owned(),
                    friendly: friendly.to_owned(),
                    shortcuts: Vec::new(),
                });
                self.contexts.len() - 1
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.contexts[self.current]
            .shortcuts
            .iter()
            .any(|s| s.present)
    }

    /// `/component/<name>`, other characters than `[A-Za-z0-9_]` as `_`.
    pub fn dbus_path(&self) -> String {
        dbus_path(&self.unique)
    }
}

pub fn dbus_path(unique: &str) -> String {
    let s: String = unique
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("/component/{s}")
}

/// Where a shortcut is: component, context, name.
pub type Address = (String, String, String);

/// What the service does after a change.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// The component's signal: `pressed`, `repeated` or `released`.
    Signal {
        component: String,
        name: String,
        phase: caelum_ipc::KeyPhase,
        time_ms: u32,
    },
    /// Run in Caelum: a desktop file's launcher, or one of Caelum's actions.
    Run(Action),
    /// Caelum's entries for `owner` get these keys (`Table::set_keys`).
    SetCaelumKeys { owner: Owner, keys: Vec<String> },
}

/// Whose `caelum.toml` entries a shortcut shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Owner {
    pub action: Action,
    /// `component/action`; `None`: entries no Plasma shortcut owns.
    pub kde: Option<String>,
}

#[derive(Default)]
pub struct Registry {
    pub components: Vec<Component>,
    pub last_serial: u64,
    blocked: bool,
    src: Option<Sources>,
    /// Caelum's shortcuts (`caelum.toml`).
    table: Vec<caelum_config::Shortcut>,
    /// Held shortcuts (R1).
    held: HashSet<Address>,
    /// Stable ids of grabbed shortcuts.
    ids: HashMap<Address, u32>,
    names: Vec<Address>,
    /// Shortcuts whose own entry names their inverse pair in the file
    /// (kglobalacceld writes one direction, in hash order: kept as read).
    inverse_keys: HashSet<Address>,
    /// Components to delete from the files at the next save.
    removed: Vec<(String, bool)>,
    /// A change waits to be saved.
    pub dirty: bool,
    pub effects: Vec<Effect>,
}

fn find<'a>(comps: &'a [Component], comp: &str) -> Option<&'a Component> {
    comps.iter().find(|c| c.unique == comp)
}

fn keys_text(keys: &[Seq]) -> String {
    if keys.is_empty() {
        return "none".into();
    }
    let mut sorted: Vec<&Seq> = keys.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .filter_map(|k| to_portable(k))
        .collect::<Vec<_>>()
        .join("\t")
}

fn keys_from_text(s: &str) -> Vec<Seq> {
    let mut out: Vec<Seq> = Vec::new();
    for part in s.split('\t') {
        if let Some(seq) = from_portable(part) {
            let seq = normalize(&seq);
            if !seq.is_empty() && !out.contains(&seq) {
                out.push(seq);
            }
        }
    }
    out
}

/// kglobalacceld's `contains`: `other`, cropped at the front, is a proper
/// prefix or a proper suffix of `key`.
fn contains(key: &[u32], other: &[u32]) -> bool {
    let min = key.len().min(other.len());
    if min == 0 {
        return false;
    }
    (0..=other.len() - min).any(|i| {
        let o = &other[i..];
        (o.len() < key.len() && key.starts_with(o)) || (o.len() < key.len() && key.ends_with(o))
    })
}

fn overlaps(key: &[u32], keys: &[Seq]) -> bool {
    keys.iter()
        .any(|o| !o.is_empty() && (o.as_slice() == key || contains(key, o) || contains(o, key)))
}

/// kscreenlocker's allow-list (`globalaccel.cpp`): what may fire while the
/// session is locked. Its patterns are unanchored, so they match parts.
pub fn allowed_while_locked(component: &str, name: &str) -> bool {
    let any = |list: &[&str]| list.iter().any(|p| name.contains(p));
    match dbus_path(component).as_str() {
        "/component/mediacontrol" => any(&[
            "stopmedia",
            "nextmedia",
            "previousmedia",
            "playpausemedia",
            "pausemedia",
            "playmedia",
        ]),
        "/component/kmix" => any(&["mute", "decrease_volume", "increase_volume"]),
        "/component/org_kde_powerdevil" => any(&[
            "Increase Screen Brightness",
            "Decrease Screen Brightness",
            "Increase Keyboard Brightness",
            "Decrease Keyboard Brightness",
            "Toggle Keyboard Backlight",
            "Turn Off Screen",
            "Sleep",
            "Hibernate",
        ]),
        "/component/KDE_Keyboard_Layout_Switcher" => any(&[
            "Switch to Next Keyboard Layout",
            "Switch to Last-Used Keyboard Layout",
            "Switch keyboard layout to ",
        ]),
        "/component/kcm_touchpad" => {
            any(&["Toggle Touchpad", "Enable Touchpad", "Disable Touchpad"])
        }
        "/component/kwin" => any(&["view_zoom_in", "view_zoom_out", "view_actual_size"]),
        _ => false,
    }
}

/// The `caelum` component's name for an action: its JSON, so the action
/// can be read back.
fn caelum_name(action: &Action) -> String {
    serde_json::to_string(action).unwrap_or_default()
}

fn caelum_friendly(action: &Action) -> String {
    let v = serde_json::to_value(action).unwrap_or_default();
    let mut text = v
        .get("action")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .replace('_', " ");
    if let Some(first) = text.get(..1) {
        text = first.to_uppercase() + &text[1..];
    }
    if let Some(obj) = v.as_object() {
        for (k, val) in obj.iter().filter(|(k, _)| *k != "action") {
            let shown = val
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| val.to_string());
            text.push_str(&format!(" {k}={shown}"));
        }
    }
    text
}

/// Whether `component`'s shortcut for `action` is an application's own,
/// though Caelum runs it (it starts or shows the application): it goes when
/// it is removed. (KWin's `activate window` scripts stay.)
fn app_owned(component: &str, action: &Action) -> bool {
    component.ends_with(".desktop")
        || component != "kwin"
            && component != CAELUM
            && matches!(action, Action::ActivateApp { .. })
}

impl Registry {
    pub fn new(src: Sources) -> Registry {
        Registry {
            src: Some(src),
            ..Registry::default()
        }
    }

    fn caelum_action(&self, comp: &str, name: &str) -> Option<Action> {
        if comp == CAELUM {
            return serde_json::from_str(name).ok();
        }
        caelum_action(self.src.as_ref()?, comp, name)
    }

    /// Whether a shortcut is Caelum's, and with which action and origin. A
    /// desktop file's shortcut is Caelum's only while `caelum.toml` has an
    /// entry imported from it (R4); otherwise kglobalacceld's rules give
    /// its keys, the service grabs them, and a press runs the action.
    fn mark_caelum(&self, comp: &str, name: &str) -> Option<(Action, Option<String>)> {
        let action = self.caelum_action(comp, name)?;
        let kde = (comp != CAELUM).then(|| format!("{comp}/{name}"));
        if comp.ends_with(".desktop")
            && !self
                .table
                .iter()
                .any(|e| e.kde == kde && e.action == action)
        {
            return None;
        }
        Some((action, kde))
    }

    /// Marks desktop files' shortcuts again after the table changed.
    fn remark_services(&mut self) {
        let mut marks = Vec::new();
        for (ci, c) in self.components.iter().enumerate() {
            if !c.unique.ends_with(".desktop") {
                continue;
            }
            for (xi, x) in c.contexts.iter().enumerate() {
                for (si, s) in x.shortcuts.iter().enumerate() {
                    marks.push((ci, xi, si, self.mark_caelum(&c.unique, &s.unique)));
                }
            }
        }
        for (ci, xi, si, mark) in marks {
            self.components[ci].contexts[xi].shortcuts[si].caelum = mark;
        }
    }

    pub fn next_serial(&mut self) -> u64 {
        self.last_serial += 1;
        self.dirty = true;
        self.last_serial
    }

    pub fn component(&self, comp: &str) -> Option<&Component> {
        find(&self.components, comp)
    }

    fn comp_mut(&mut self, comp: &str) -> Option<&mut Component> {
        self.components.iter_mut().find(|c| c.unique == comp)
    }

    /// The component and context an action id names: `comp|ctx`, or the
    /// component's current context (`KGlobalAccelDPrivate::findAction`).
    pub fn split(&self, comp: &str) -> (String, String) {
        match comp.split_once('|') {
            Some((c, ctx)) => (c.to_owned(), ctx.to_owned()),
            None => {
                let ctx = self
                    .component(comp)
                    .map(|c| c.contexts[c.current].unique.clone())
                    .unwrap_or_else(|| "default".into());
                (comp.to_owned(), ctx)
            }
        }
    }

    pub fn shortcut(&self, a: &Address) -> Option<&Shortcut> {
        self.component(&a.0)?
            .context(&a.1)?
            .shortcuts
            .iter()
            .find(|s| s.unique == a.2)
    }

    fn shortcut_mut(&mut self, a: &Address) -> Option<&mut Shortcut> {
        self.comp_mut(&a.0)?
            .contexts
            .iter_mut()
            .find(|c| c.unique == a.1)?
            .shortcuts
            .iter_mut()
            .find(|s| s.unique == a.2)
    }

    /// `findAction(actionId)`.
    pub fn find_action(&self, comp: &str, name: &str) -> Option<Address> {
        let (c, ctx) = self.split(comp);
        let a = (c, ctx, name.to_owned());
        self.shortcut(&a).map(|_| a)
    }

    /// The keys a shortcut has: for Caelum's, those of its `caelum.toml`
    /// entries (R2).
    pub fn keys(&self, s: &Shortcut) -> Vec<Seq> {
        match &s.caelum {
            Some((action, kde)) => self.table_keys(&Owner {
                action: action.clone(),
                kde: kde.clone(),
            }),
            None => s.keys.clone(),
        }
    }

    fn owned_by_kde(&self, e: &caelum_config::Shortcut) -> bool {
        e.kde.as_ref().is_some_and(|k| {
            k.split_once('/')
                .and_then(|(c, n)| self.caelum_action(c, n))
                .is_some_and(|a| a == e.action)
        })
    }

    /// R2's `owns`.
    pub fn owns(&self, owner: &Owner, e: &caelum_config::Shortcut) -> bool {
        e.action == owner.action
            && match &owner.kde {
                Some(k) => e.kde.as_deref() == Some(k.as_str()),
                None => !self.owned_by_kde(e),
            }
    }

    fn table_keys(&self, owner: &Owner) -> Vec<Seq> {
        let mut out: Vec<Seq> = Vec::new();
        for e in self.table.iter().filter(|e| self.owns(owner, e)) {
            for k in &e.keys {
                if let Some(q) = from_caelum(k)
                    && !out.contains(&vec![q])
                {
                    out.push(vec![q]);
                }
            }
        }
        out
    }

    // ----- loading and saving -----

    /// `GlobalShortcutsRegistry::loadSettings`: the rc file, the serials,
    /// then the desktop files' launchers.
    pub fn load(&mut self, rc: &Ini, state: &Ini, services: &[ServiceShortcuts]) {
        self.last_serial = state
            .get(&["$General"], "LastSerial")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        for group in rc.children(&[]) {
            if group == "services" || group.ends_with(".desktop") {
                continue;
            }
            let friendly = rc
                .get(&[&group], "_k_friendly_name")
                .unwrap_or("")
                .to_owned();
            let mut comp = Component::new(&group, &friendly);
            for ctx in rc.children(&[&group]) {
                if ctx == "Friendly Name" || ctx.starts_with('$') {
                    continue;
                }
                let f = rc.get(&[&group, &ctx], "_k_friendly_name").unwrap_or("");
                let i = comp.context_index(&ctx, f);
                comp.current = i;
                self.load_context(&mut comp, rc, state, &[&group, &ctx], &[&group, &ctx]);
            }
            comp.current = 0;
            self.load_context(&mut comp, rc, state, &[&group], &[&group]);
            self.components.push(comp);
        }
        for s in services {
            if self.component(&s.id).is_none() {
                let c = self.service_component(s, rc, state);
                self.components.push(c);
            }
        }
        // `[services]` entries of desktop files no longer installed.
        for id in rc.children(&["services"]) {
            if self.component(&id).is_none()
                && let Some(s) = self.find_service(&id)
            {
                let c = self.service_component(&s, rc, state);
                self.components.push(c);
            }
        }
        self.sync_caelum_component();
    }

    fn load_context(
        &mut self,
        comp: &mut Component,
        rc: &Ini,
        state: &Ini,
        path: &[&str],
        state_path: &[&str],
    ) {
        let entries: Vec<(String, String)> = rc
            .entries(path)
            .filter(|(k, _)| *k != "_k_friendly_name")
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        for (name, value) in entries {
            let entry = split_list(&value);
            if entry.len() != 3 {
                continue;
            }
            let serial = state
                .get(state_path, &name)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            self.register_loaded(
                comp,
                &name,
                &entry[2],
                keys_from_text(&entry[0]),
                keys_from_text(&entry[1]),
                serial,
                false,
            );
        }
        let inverse: Vec<(String, String)> = rc
            .entries(&[path, &["$InverseAction"]].concat())
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        for (a, v) in inverse {
            let list = split_list(&v);
            if let [b] = list.as_slice() {
                let ctx = &mut comp.contexts[comp.current];
                let has = |n: &str| ctx.shortcuts.iter().any(|s| s.unique == n);
                if has(&a) && has(b) {
                    let ctx_name = ctx.unique.clone();
                    self.inverse_keys
                        .insert((comp.unique.clone(), ctx_name, a.clone()));
                    let ctx = &mut comp.contexts[comp.current];
                    for s in ctx.shortcuts.iter_mut() {
                        if s.unique == a && s.inverse.is_empty() {
                            s.inverse = b.clone();
                        } else if s.unique == *b && s.inverse.is_empty() {
                            s.inverse = a.clone();
                        }
                    }
                }
            }
        }
    }

    /// `Component::registerShortcut` for a shortcut read from the files.
    #[allow(clippy::too_many_arguments)]
    fn register_loaded(
        &mut self,
        comp: &mut Component,
        name: &str,
        friendly: &str,
        keys: Vec<Seq>,
        defaults: Vec<Seq>,
        serial: u64,
        present: bool,
    ) {
        let serial = if serial == 0 {
            self.next_serial()
        } else {
            serial
        };
        let caelum = self.mark_caelum(&comp.unique, name);
        let present = present || caelum.is_some();
        let ctx = &mut comp.contexts[comp.current];
        ctx.shortcuts.retain(|s| s.unique != name);
        ctx.shortcuts.push(Shortcut {
            unique: name.to_owned(),
            friendly: friendly.to_owned(),
            keys,
            defaults,
            present,
            fresh: false,
            serial,
            inverse: String::new(),
            caelum,
            stored: true,
        });
    }

    /// Applications were installed or removed (`refreshServices`): the new
    /// ones' launchers get the keys of the rc file, else their defaults.
    pub fn refresh_services(&mut self, services: &[ServiceShortcuts], rc: &Ini, state: &Ini) {
        let gone = |c: &Component| c.service.as_ref().is_some_and(|p| !p.exists());
        self.components.retain(|c| !gone(c));
        self.release_inactive();
        for s in services {
            if self.component(&s.id).is_none() {
                let c = self.service_component(s, rc, state);
                self.components.push(c);
            }
        }
    }

    fn find_service(&self, id: &str) -> Option<ServiceShortcuts> {
        let src = self.src.as_ref()?;
        src.data_dirs()
            .iter()
            .flat_map(|d| {
                [
                    d.join("applications").join(id),
                    d.join("kglobalaccel").join(id),
                ]
            })
            .find(|p| p.exists())
            .and_then(|p| service_shortcuts(&p))
    }

    /// `KServiceActionComponent::loadSettings`.
    fn service_component(&mut self, s: &ServiceShortcuts, rc: &Ini, state: &Ini) -> Component {
        let mut comp = Component::new(&s.id, &s.name);
        comp.service = Some(s.path.clone());
        let group = ["services", s.id.as_str()];
        let add = |reg: &mut Registry,
                   comp: &mut Component,
                   name: &str,
                   friendly: &str,
                   defaults: &[String]| {
            let defaults: Vec<Seq> = keys_from_text(&defaults.join("\t"));
            let keys = rc
                .get(&group, name)
                .map(keys_from_text)
                .unwrap_or_else(|| defaults.clone());
            let serial = state
                .get(&group, name)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            reg.register_loaded(comp, name, friendly, keys, defaults, serial, true);
        };
        for (name, friendly, defaults) in &s.actions {
            add(self, &mut comp, name, friendly, defaults);
        }
        if let Some(defaults) = &s.launch {
            add(self, &mut comp, "_launch", &s.name, defaults);
        }
        comp
    }

    /// Writes the components into the files' groups as kglobalacceld does
    /// (`writeSettings`); a component without shortcuts is deleted.
    pub fn save(&mut self, rc: &mut Ini, state: &mut Ini) {
        state.set(&["$General"], "LastSerial", self.last_serial.to_string());
        for (name, service) in std::mem::take(&mut self.removed) {
            let path: Vec<&str> = if service {
                vec!["services", &name]
            } else {
                vec![&name]
            };
            rc.delete_tree(&path);
            state.delete_tree(&path);
        }
        let mut gone = Vec::new();
        for comp in &self.components {
            if comp.unique == CAELUM {
                continue;
            }
            let service = comp.service.is_some();
            let base: Vec<&str> = if service {
                vec!["services", &comp.unique]
            } else {
                vec![&comp.unique]
            };
            if comp.contexts.iter().all(|c| c.shortcuts.is_empty()) {
                rc.delete_tree(&base);
                state.delete_tree(&base);
                gone.push(comp.unique.clone());
                continue;
            }
            // Caelum's shortcuts that the rc file did not hold stay out.
            let written = |s: &&Shortcut| {
                !s.fresh && !s.unique.starts_with("_k_session:") && (s.caelum.is_none() || s.stored)
            };
            let only_caelum = comp
                .contexts
                .iter()
                .flat_map(|c| &c.shortcuts)
                .all(|s| s.caelum.is_some() && !s.stored);
            if only_caelum && rc.entries(&base).next().is_none() {
                continue;
            }
            rc.delete_tree(&base);
            state.delete_tree(&base);
            for ctx in &comp.contexts {
                let path: Vec<&str> = if ctx.unique == "default" {
                    base.clone()
                } else {
                    [base.as_slice(), &[ctx.unique.as_str()]].concat()
                };
                if !service {
                    let friendly = if ctx.unique == "default" {
                        comp.friendly_name()
                    } else {
                        &ctx.friendly
                    };
                    rc.set(&path, "_k_friendly_name", friendly.to_owned());
                }
                let inverse_path: Vec<&str> = [path.as_slice(), &["$InverseAction"]].concat();
                let named_first = |s: &&Shortcut| {
                    self.inverse_keys.contains(&(
                        comp.unique.clone(),
                        ctx.unique.clone(),
                        s.unique.clone(),
                    ))
                };
                for s in ctx.shortcuts.iter().filter(written).filter(named_first) {
                    if !s.inverse.is_empty() && rc.get(&inverse_path, &s.inverse).is_none() {
                        rc.set(&inverse_path, &s.unique, join_list(&[&s.inverse]));
                    }
                }
                for s in ctx.shortcuts.iter().filter(written) {
                    if service {
                        if s.keys != s.defaults {
                            rc.set(&path, &s.unique, keys_text(&s.keys));
                        }
                    } else {
                        let entry = [
                            keys_text(&s.keys),
                            keys_text(&s.defaults),
                            s.friendly.clone(),
                        ];
                        rc.set(
                            &path,
                            &s.unique,
                            join_list(&entry.iter().map(String::as_str).collect::<Vec<_>>()),
                        );
                    }
                    state.set(&base, &s.unique, s.serial.to_string());
                    if !s.inverse.is_empty() && rc.get(&inverse_path, &s.inverse).is_none() {
                        rc.set(&inverse_path, &s.unique, join_list(&[&s.inverse]));
                    }
                }
            }
        }
        self.components.retain(|c| !gone.contains(&c.unique));
        self.dirty = false;
    }

    // ----- Caelum's table -----

    /// Caelum's shortcuts changed (`caelum.toml` read again).
    pub fn set_table(&mut self, table: Vec<caelum_config::Shortcut>) {
        self.table = table;
        // Entries imported from a Plasma shortcut the files do not know.
        let origins: Vec<(String, String)> = self
            .table
            .iter()
            .filter(|e| self.owned_by_kde(e))
            .filter_map(|e| {
                let (c, n) = e.kde.as_ref()?.split_once('/')?;
                // An application's shortcut that was removed stays removed.
                let removed = e.keys.is_empty() && app_owned(c, &e.action);
                (!removed).then(|| (c.to_owned(), n.to_owned()))
            })
            .collect();
        for (comp, name) in origins {
            if self.find_action(&comp, &name).is_none() {
                if self.component(&comp).is_none() {
                    let c = match self.find_service(&comp) {
                        Some(s) => self.service_component(&s, &Ini::default(), &Ini::default()),
                        None => Component::new(&comp, ""),
                    };
                    self.components.push(c);
                }
                if self.find_action(&comp, &name).is_none() {
                    let serial = self.next_serial();
                    let caelum = self.mark_caelum(&comp, &name);
                    if let Some(c) = self.comp_mut(&comp) {
                        c.contexts[0].shortcuts.push(Shortcut {
                            unique: name.clone(),
                            friendly: name.clone(),
                            keys: Vec::new(),
                            defaults: Vec::new(),
                            present: true,
                            fresh: false,
                            serial,
                            inverse: String::new(),
                            caelum,
                            stored: false,
                        });
                    }
                }
            }
        }
        self.remark_services();
        self.sync_caelum_component();
        self.release_inactive();
    }

    /// The `caelum` component: one shortcut per action of the entries no
    /// Plasma shortcut owns.
    fn sync_caelum_component(&mut self) {
        let mut actions: Vec<Action> = Vec::new();
        for e in &self.table {
            if !self.owned_by_kde(e) && !actions.contains(&e.action) {
                actions.push(e.action.clone());
            }
        }
        self.components.retain(|c| c.unique != CAELUM);
        if actions.is_empty() {
            return;
        }
        let mut comp = Component::new(CAELUM, "Caelum");
        for a in actions {
            comp.contexts[0].shortcuts.push(Shortcut {
                unique: caelum_name(&a),
                friendly: caelum_friendly(&a),
                keys: Vec::new(),
                defaults: Vec::new(),
                present: true,
                fresh: false,
                serial: 0,
                inverse: String::new(),
                caelum: Some((a, None)),
                stored: false,
            });
        }
        self.components.push(comp);
    }

    // ----- the D-Bus methods (kglobalacceld.cpp) -----

    /// `doRegister`.
    pub fn do_register(&mut self, id: &[String]) {
        let [comp, name, comp_friendly, friendly, ..] = id else {
            return;
        };
        match self.find_action(comp, name) {
            Some(a) => {
                let mut changed = false;
                if let Some(s) = self.shortcut_mut(&a)
                    && !friendly.is_empty()
                    && s.friendly != *friendly
                {
                    s.friendly = friendly.clone();
                    changed = true;
                }
                if let Some(c) = self.comp_mut(&a.0)
                    && !comp_friendly.is_empty()
                    && c.friendly != *comp_friendly
                {
                    c.friendly = comp_friendly.clone();
                    changed = true;
                }
                self.dirty |= changed;
            }
            None => self.add_action(comp, name, comp_friendly, friendly),
        }
    }

    /// `addAction`: a fresh shortcut, not present.
    fn add_action(&mut self, comp: &str, name: &str, comp_friendly: &str, friendly: &str) {
        let (comp, ctx) = match comp.split_once('|') {
            Some((c, x)) => (c.to_owned(), x.to_owned()),
            None => (comp.to_owned(), "default".to_owned()),
        };
        if comp.is_empty() {
            return;
        }
        if self.component(&comp).is_none() {
            let c = if comp.ends_with(".desktop") {
                let Some(s) = self.find_service(&comp) else {
                    return;
                };
                self.service_component(&s, &Ini::default(), &Ini::default())
            } else {
                Component::new(&comp, comp_friendly)
            };
            self.components.push(c);
        }
        let serial = self.next_serial();
        let caelum = self.mark_caelum(&comp, name);
        let Some(c) = self.comp_mut(&comp) else {
            return;
        };
        let i = c.context_index(&ctx, "");
        if c.contexts[i].shortcuts.iter().any(|s| s.unique == name) {
            return;
        }
        c.contexts[i].shortcuts.push(Shortcut {
            unique: name.to_owned(),
            friendly: friendly.to_owned(),
            keys: Vec::new(),
            defaults: Vec::new(),
            present: false,
            fresh: true,
            serial,
            inverse: String::new(),
            caelum,
            stored: false,
        });
    }

    /// `setShortcutKeys`; returns the keys the shortcut has afterwards.
    pub fn set_shortcut_keys(&mut self, id: &[String], keys: &[Seq], flags: u32) -> Vec<Seq> {
        let (Some(comp), Some(name)) = (id.first(), id.get(1)) else {
            return Vec::new();
        };
        let Some(a) = self.find_action(comp, name) else {
            return Vec::new();
        };
        let mut normalized: Vec<Seq> = Vec::new();
        for k in keys {
            let n = normalize(k);
            if !n.is_empty() && !normalized.contains(&n) {
                normalized.push(n);
            }
        }
        let Some(s) = self.shortcut(&a).cloned() else {
            return Vec::new();
        };
        if flags & IS_DEFAULT != 0 {
            if s.defaults != normalized {
                if let Some(m) = self.shortcut_mut(&a) {
                    m.defaults = normalized.clone();
                }
                self.dirty = true;
            }
            return normalized;
        }
        let autoloading = flags & NO_AUTOLOADING == 0;
        let set_present = flags & SET_PRESENT != 0;
        if autoloading && !s.fresh {
            if !s.present && set_present {
                self.set_present(&a, true);
            }
            return self.keys(&s);
        }
        self.set_keys(&a, normalized, autoloading && s.fresh);
        if set_present {
            self.set_present(&a, true);
        }
        if let Some(m) = self.shortcut_mut(&a) {
            m.fresh = false;
        }
        self.dirty = true;
        let s = self.shortcut(&a).cloned();
        s.map(|s| self.keys(&s)).unwrap_or_default()
    }

    /// `GlobalShortcut::setKeys`. A held shortcut is released first. For
    /// Caelum's shortcuts the keys go to `caelum.toml` (single chords only:
    /// Caelum's table has no sequences); a registration does not override
    /// entries the table already has.
    fn set_keys(&mut self, a: &Address, keys: Vec<Seq>, registering: bool) {
        self.release(a, 0);
        let Some(s) = self.shortcut(a).cloned() else {
            return;
        };
        match s.caelum {
            Some((action, kde)) => {
                let owner = Owner { action, kde };
                if registering && self.table.iter().any(|e| self.owns(&owner, e)) {
                    return;
                }
                let caelum_keys: Vec<String> = keys
                    .iter()
                    .filter(|k| k.len() == 1)
                    .flat_map(|k| to_caelum_key(k[0]))
                    .collect();
                // The table is what the compositor runs; this copy follows
                // it at once, the file a moment later.
                let mut kept = false;
                let mut next = Vec::new();
                for e in std::mem::take(&mut self.table) {
                    if self.owns(&owner, &e) {
                        if !kept {
                            kept = true;
                            next.push(caelum_config::Shortcut {
                                keys: caelum_keys.clone(),
                                ..e
                            });
                        }
                    } else {
                        next.push(e);
                    }
                }
                if !kept && !caelum_keys.is_empty() {
                    next.push(caelum_config::Shortcut {
                        keys: caelum_keys.clone(),
                        action: owner.action.clone(),
                        kde: owner.kde.clone(),
                    });
                }
                self.table = next;
                self.effects.push(Effect::SetCaelumKeys {
                    owner,
                    keys: caelum_keys,
                });
            }
            None => {
                if let Some(m) = self.shortcut_mut(a) {
                    m.keys = keys;
                }
            }
        }
    }

    fn set_present(&mut self, a: &Address, present: bool) {
        if let Some(m) = self.shortcut_mut(a) {
            // Caelum's are always present: Caelum implements them.
            m.present = present || m.caelum.is_some();
        }
        self.release_inactive();
    }

    /// `setForeignShortcutKeys`: also tells the application
    /// (`yourShortcutsChanged`); the caller sends that with these keys.
    pub fn set_foreign_shortcut_keys(&mut self, id: &[String], keys: &[Seq]) -> Option<Vec<Seq>> {
        let (comp, name) = (id.first()?, id.get(1)?);
        self.find_action(comp, name)?;
        Some(self.set_shortcut_keys(id, keys, NO_AUTOLOADING))
    }

    /// `setInactive`.
    pub fn set_inactive(&mut self, id: &[String]) {
        let (Some(comp), Some(name)) = (id.first(), id.get(1)) else {
            return;
        };
        if let Some(a) = self.find_action(comp, name) {
            self.set_present(&a, false);
        }
    }

    /// `unregister`: the shortcut is removed from every context.
    pub fn unregister(&mut self, comp: &str, name: &str) -> bool {
        let Some(a) = self.find_action(comp, name) else {
            return false;
        };
        let contexts: Vec<String> = self
            .component(&a.0)
            .map(|c| c.contexts.iter().map(|x| x.unique.clone()).collect())
            .unwrap_or_default();
        for ctx in contexts {
            self.release(&(a.0.clone(), ctx.clone(), a.2.clone()), 0);
        }
        if let Some(c) = self.comp_mut(&a.0) {
            for ctx in c.contexts.iter_mut() {
                ctx.shortcuts.retain(|s| s.unique != a.2);
            }
        }
        self.dirty = true;
        true
    }

    /// `Component::cleanUp`: shortcuts of the current context that no
    /// application has registered are removed; a desktop file's are all.
    /// Those that Caelum runs for the application lose their keys.
    pub fn clean_up(&mut self, comp: &str) -> bool {
        let Some(c) = self.component(comp) else {
            return false;
        };
        let service = c.service.is_some();
        let ctx = c.contexts[c.current].unique.clone();
        let names: Vec<String> = c.contexts[c.current]
            .shortcuts
            .iter()
            .filter(|s| {
                let caelum = s.caelum.as_ref();
                service || !s.present || caelum.is_some_and(|(a, _)| app_owned(comp, a))
            })
            .map(|s| s.unique.clone())
            .collect();
        for n in &names {
            let a = (comp.to_owned(), ctx.clone(), n.clone());
            match self.shortcut(&a).is_some_and(|s| s.caelum.is_some()) {
                true => self.set_keys(&a, Vec::new(), false),
                false => self.release(&a, 0),
            }
        }
        if let Some(c) = self.comp_mut(comp) {
            let cur = c.current;
            c.contexts[cur]
                .shortcuts
                .retain(|s| !names.contains(&s.unique));
        }
        if !names.is_empty() {
            self.dirty = true;
        }
        if self
            .component(comp)
            .is_some_and(|c| c.contexts.iter().all(|x| x.shortcuts.is_empty()))
        {
            self.components.retain(|c| c.unique != comp);
            self.removed.push((comp.to_owned(), service));
        }
        !names.is_empty()
    }

    /// `activateGlobalShortcutContext`.
    pub fn activate_context(&mut self, comp: &str, ctx: &str) {
        if let Some(c) = self.comp_mut(comp) {
            let i = c.context_index(ctx, "TODO4");
            c.current = i;
        }
        self.release_inactive();
    }

    /// `blockGlobalShortcuts`: no grabs while blocked.
    pub fn block(&mut self, block: bool) {
        self.blocked = block;
        self.release_inactive();
    }

    /// `setInverseShortcutActions`.
    pub fn set_inverse(&mut self, comp: &str, forward: &str, backward: &str, flags: u32) -> bool {
        if flags != 0 {
            return false;
        }
        let (Some(f), Some(b)) = (
            self.find_action(comp, forward),
            self.find_action(comp, backward),
        ) else {
            return false;
        };
        let fi = self
            .shortcut(&f)
            .map(|s| s.inverse.clone())
            .unwrap_or_default();
        let bi = self
            .shortcut(&b)
            .map(|s| s.inverse.clone())
            .unwrap_or_default();
        if fi == backward && bi == forward {
            return true;
        }
        if !fi.is_empty() || !bi.is_empty() {
            return false;
        }
        if let Some(s) = self.shortcut_mut(&f) {
            s.inverse = backward.to_owned();
        }
        if let Some(s) = self.shortcut_mut(&b) {
            s.inverse = forward.to_owned();
        }
        self.dirty = true;
        true
    }

    /// Every shortcut, with where it is.
    pub fn all(&self) -> impl Iterator<Item = (&Component, &Context, &Shortcut)> {
        self.components.iter().flat_map(|c| {
            c.contexts
                .iter()
                .flat_map(move |x| x.shortcuts.iter().map(move |s| (c, x, s)))
        })
    }

    /// `getShortcutsByKey` with `MatchType` 0 equal, 1 shadows, 2 shadowed.
    pub fn shortcuts_by_key(
        &self,
        key: &[u32],
        kind: i32,
    ) -> Vec<(&Component, &Context, &Shortcut)> {
        let key = normalize(key);
        if key.is_empty() {
            return Vec::new();
        }
        self.all()
            .filter(|(_, _, s)| {
                self.keys(s).iter().any(|o| match kind {
                    1 => contains(&key, o),
                    2 => contains(o, &key),
                    _ => *o == key,
                })
            })
            .collect()
    }

    /// `actionList`: the lowest serial's shortcut for a key.
    pub fn action_for_key(&self, key: &[u32]) -> Option<(&Component, &Context, &Shortcut)> {
        self.shortcuts_by_key(key, 0)
            .into_iter()
            .min_by_key(|(_, _, s)| s.serial)
    }

    /// `isShortcutAvailable`: no shortcut of another component (or of the
    /// same component's `context`) overlaps the key.
    pub fn available(&self, key: &[u32], comp: &str) -> bool {
        let key = normalize(key);
        let (comp, ctx) = match comp.split_once('|') {
            Some((c, x)) => (c, x),
            None => (comp, "default"),
        };
        self.components.iter().all(|c| {
            c.contexts
                .iter()
                .filter(|x| c.unique != comp || x.unique == ctx)
                .all(|x| x.shortcuts.iter().all(|s| !overlaps(&key, &self.keys(s))))
        })
    }

    // ----- grabs and key events -----

    fn active(&self, a: &Address) -> bool {
        let Some(c) = self.component(&a.0) else {
            return false;
        };
        let Some(s) = self.shortcut(a) else {
            return false;
        };
        !self.blocked && s.present && s.caelum.is_none() && c.contexts[c.current].unique == a.1
    }

    fn id_of(&mut self, a: &Address) -> u32 {
        if let Some(id) = self.ids.get(a) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.names.push(a.clone());
        self.ids.insert(a.clone(), id);
        id
    }

    /// What the compositor must grab: every key of every active shortcut
    /// that is the application's, lowest serial first (R3).
    pub fn grabs(&mut self) -> Vec<GlobalGrab> {
        let mut active: Vec<(u64, Address, Vec<Seq>, bool)> = self
            .all()
            .map(|(c, x, s)| ((c.unique.clone(), x.unique.clone(), s.unique.clone()), s))
            .filter(|(a, _)| self.active(a))
            .map(|(a, s)| {
                (
                    s.serial,
                    a.clone(),
                    s.keys.clone(),
                    allowed_while_locked(&a.0, &a.2),
                )
            })
            .collect();
        active.sort_by_key(|(serial, ..)| *serial);
        let mut out = Vec::new();
        for (_, a, keys, while_locked) in active {
            let id = self.id_of(&a);
            for seq in keys {
                for alt in to_caelum(&seq) {
                    out.push(GlobalGrab {
                        id,
                        keys: alt,
                        while_locked,
                    });
                }
            }
        }
        out
    }

    /// A grabbed key went down, repeated or came up (R1).
    pub fn key_event(&mut self, id: u32, phase: caelum_ipc::KeyPhase, time_ms: u32) {
        use caelum_ipc::KeyPhase as P;
        let Some(a) = self.names.get(id as usize).cloned() else {
            return;
        };
        match phase {
            P::Pressed => {
                if !self.active(&a) || self.held.contains(&a) {
                    return;
                }
                self.held.insert(a.clone());
                self.emit(&a, P::Pressed, time_ms);
            }
            P::Repeated => {
                if self.held.contains(&a) {
                    self.emit(&a, P::Repeated, time_ms);
                }
            }
            P::Released => self.release(&a, time_ms),
        }
    }

    fn emit(&mut self, a: &Address, phase: caelum_ipc::KeyPhase, time_ms: u32) {
        let service = self.component(&a.0).is_some_and(|c| c.service.is_some());
        if service {
            // A desktop file's shortcut launches it (or its action) on press.
            if phase == caelum_ipc::KeyPhase::Pressed
                && let Some(run) = self.service_run(a)
            {
                self.effects.push(Effect::Run(run));
            }
            return;
        }
        self.effects.push(Effect::Signal {
            component: a.0.clone(),
            name: a.2.clone(),
            phase,
            time_ms,
        });
    }

    /// The Caelum action that does what a desktop file's shortcut does:
    /// Caelum's own (a launch, the launcher for KRunner), else the
    /// desktop action's command.
    fn service_run(&self, a: &Address) -> Option<Action> {
        if let Some(action) = self.caelum_action(&a.0, &a.2) {
            return Some(action);
        }
        let c = self.component(&a.0)?;
        let ini = Ini::open(c.service.as_ref()?).ok()?;
        let exec = ini.get(&[&format!("Desktop Action {}", a.2)], "Exec")?;
        let command = exec_argv(exec);
        (!command.is_empty()).then_some(Action::Spawn { command })
    }

    /// Releases `a` if it is held (R1's `release` and `drop`).
    fn release(&mut self, a: &Address, time_ms: u32) {
        if self.held.remove(a) {
            self.emit(a, caelum_ipc::KeyPhase::Released, time_ms);
        }
    }

    /// Releases every held shortcut that stopped being active.
    fn release_inactive(&mut self) {
        let gone: Vec<Address> = self
            .held
            .iter()
            .filter(|a| !self.active(a))
            .cloned()
            .collect();
        for a in gone {
            self.release(&a, 0);
        }
    }

    /// The compositor went away: every held shortcut is released (R1).
    pub fn release_all(&mut self) {
        let held: Vec<Address> = self.held.iter().cloned().collect();
        for a in held {
            self.release(&a, 0);
        }
    }

    /// `Component::invokeShortcut`: Pressed then Released (R1); Caelum's
    /// shortcuts run their action, a desktop file's launch.
    pub fn invoke(&mut self, comp: &str, name: &str, ctx: Option<&str>) {
        let ctx = ctx.map(str::to_owned).unwrap_or_else(|| "default".into());
        let a = (comp.to_owned(), ctx, name.to_owned());
        let Some(s) = self.shortcut(&a).cloned() else {
            return;
        };
        if let Some((action, _)) = s.caelum {
            self.effects.push(Effect::Run(action));
            return;
        }
        if self.held.contains(&a) {
            return;
        }
        self.emit(&a, caelum_ipc::KeyPhase::Pressed, 0);
        self.emit(&a, caelum_ipc::KeyPhase::Released, 0);
    }
}

/// A desktop entry's `Exec` as argv: quoting per the Desktop Entry
/// specification, field codes dropped (nothing is opened).
pub fn exec_argv(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ' ' | '\t' if !quoted => {
                if started || !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            // `%%` is a percent sign; other field codes are dropped.
            '%' => {
                if chars.next() == Some('%') {
                    cur.push('%');
                }
            }
            c => cur.push(c),
        }
    }
    if started || !cur.is_empty() {
        args.push(cur);
    }
    args.retain(|a| !a.is_empty());
    args
}

#[cfg(test)]
mod tests;
