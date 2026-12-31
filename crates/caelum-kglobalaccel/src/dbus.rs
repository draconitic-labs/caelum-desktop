//! `org.kde.KGlobalAccel` on `/kglobalaccel` and
//! `org.kde.kglobalaccel.Component` on `/component/<name>`, with the wire
//! types of KF6's `kglobalaccel` (`QKeySequence` as `(ai)`,
//! `KGlobalShortcutInfo` as `(ssssssaiai)`).

use caelum_ipc::KeyPhase;
use caelum_sysui::bus::{introspect_reply, properties_reply, unknown_method};
use wisp::dbus::{Kind, Message, Value};

use crate::registry::{Component, Context, Registry, Seq, Shortcut};

pub const NAME: &str = "org.kde.kglobalaccel";
pub const PATH: &str = "/kglobalaccel";
pub const IFACE: &str = "org.kde.KGlobalAccel";
pub const COMPONENT: &str = "org.kde.kglobalaccel.Component";

fn seq_value(seq: &[u32]) -> Value {
    let ints = (0..4)
        .map(|i| Value::I32(seq.get(i).copied().unwrap_or(0) as i32))
        .collect();
    Value::Struct(vec![Value::Array("i".into(), ints)])
}

fn seqs_value(keys: &[Seq]) -> Value {
    Value::Array("(ai)".into(), keys.iter().map(|k| seq_value(k)).collect())
}

fn firsts(keys: &[Seq]) -> Value {
    Value::Array(
        "i".into(),
        keys.iter()
            .map(|k| Value::I32(k.first().copied().unwrap_or(0) as i32))
            .collect(),
    )
}

fn strs(items: Vec<String>) -> Value {
    Value::Array("s".into(), items.into_iter().map(Value::Str).collect())
}

fn int(v: &Value) -> Option<u32> {
    match v {
        Value::I32(i) => Some(*i as u32),
        Value::U32(u) => Some(*u),
        _ => None,
    }
}

fn parse_seq(v: &Value) -> Seq {
    let ints = match v {
        Value::Struct(f) => f.first().map(Value::items).unwrap_or(&[]),
        other => other.items(),
    };
    ints.iter()
        .filter_map(int)
        .filter(|&k| k != 0)
        .take(4)
        .collect()
}

fn parse_seqs(v: Option<&Value>) -> Vec<Seq> {
    v.map(|v| {
        v.items()
            .iter()
            .map(parse_seq)
            .filter(|s| !s.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// `ai` of single keys (the deprecated `int` calls).
fn parse_ints(v: Option<&Value>) -> Vec<Seq> {
    v.map(|v| {
        v.items()
            .iter()
            .filter_map(int)
            .filter(|&k| k != 0)
            .map(|k| vec![k])
            .collect()
    })
    .unwrap_or_default()
}

fn parse_strs(v: Option<&Value>) -> Vec<String> {
    v.map(|v| {
        v.items()
            .iter()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    })
    .unwrap_or_default()
}

fn arg_str(call: &Message, i: usize) -> String {
    call.body
        .get(i)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn info(reg: &Registry, c: &Component, x: &Context, s: &Shortcut) -> Value {
    Value::Struct(vec![
        Value::str(&s.unique),
        Value::str(&s.friendly),
        Value::str(&c.unique),
        Value::str(c.friendly_name()),
        Value::str(&x.unique),
        Value::str(&x.friendly),
        firsts(&reg.keys(s)),
        firsts(&s.defaults),
    ])
}

fn infos<'a>(
    reg: &Registry,
    items: impl IntoIterator<Item = (&'a Component, &'a Context, &'a Shortcut)>,
) -> Value {
    Value::Array(
        "(ssssssaiai)".into(),
        items
            .into_iter()
            .map(|(c, x, s)| info(reg, c, x, s))
            .collect(),
    )
}

/// The signals that tell an application its shortcut fired.
pub fn key_signal(component: &str, name: &str, phase: KeyPhase, time_ms: u32) -> Message {
    let member = match phase {
        KeyPhase::Pressed => "globalShortcutPressed",
        KeyPhase::Repeated => "globalShortcutRepeated",
        KeyPhase::Released => "globalShortcutReleased",
    };
    Message::signal(
        &crate::registry::dbus_path(component),
        COMPONENT,
        member,
        vec![
            Value::str(component),
            Value::str(name),
            Value::I64(i64::from(time_ms)),
        ],
    )
}

/// Answers one message; returns the reply and any signals to send.
pub fn handle(reg: &mut Registry, call: &Message) -> Vec<Message> {
    if call.kind != Kind::Call {
        return Vec::new();
    }
    let path = call.path.as_deref().unwrap_or("");
    let iface = call.interface.as_deref();
    if iface == Some("org.freedesktop.DBus.Peer") {
        return vec![match call.member.as_deref() {
            Some("Ping") => Message::reply_to(call, vec![]),
            Some("GetMachineId") => {
                let id = std::fs::read_to_string("/etc/machine-id").unwrap_or_default();
                Message::reply_to(call, vec![Value::str(id.trim())])
            }
            _ => unknown_method(call),
        }];
    }
    if path == PATH {
        if let Some(r) = introspect_reply(call, &main_xml()) {
            return vec![r];
        }
        if iface.is_none() || iface == Some(IFACE) {
            return main_call(reg, call);
        }
        return vec![unknown_method(call)];
    }
    if let Some(c) = reg.components.iter().find(|c| c.dbus_path() == path) {
        let unique = c.unique.clone();
        let friendly = c.friendly_name().to_owned();
        if let Some(r) = introspect_reply(call, &component_xml()) {
            return vec![r];
        }
        if let Some(r) = properties_reply(call, |i| {
            if i == COMPONENT {
                vec![
                    ("friendlyName", Value::str(&friendly)),
                    ("uniqueName", Value::str(&unique)),
                ]
            } else {
                vec![]
            }
        }) {
            return vec![r];
        }
        if iface.is_none() || iface == Some(COMPONENT) {
            return vec![component_call(reg, &unique, call)];
        }
        return vec![unknown_method(call)];
    }
    // Parents of the objects, for tools that walk the tree.
    let children: Vec<String> = match path {
        "/" => vec!["kglobalaccel".into(), "component".into()],
        "/component" => reg
            .components
            .iter()
            .map(|c| c.dbus_path()["/component/".len()..].to_owned())
            .collect(),
        _ => {
            return vec![Message::error(
                call,
                "org.freedesktop.DBus.Error.UnknownObject",
                &format!("no object {path}"),
            )];
        }
    };
    let xml = format!(
        "<node>{}</node>",
        children
            .iter()
            .map(|c| format!("<node name=\"{c}\"/>"))
            .collect::<String>()
    );
    vec![introspect_reply(call, &xml).unwrap_or_else(|| unknown_method(call))]
}

fn main_call(reg: &mut Registry, call: &Message) -> Vec<Message> {
    let b = &call.body;
    let id = || parse_strs(b.first());
    let reply = |body: Vec<Value>| Message::reply_to(call, body);
    let found = |reg: &Registry, id: &[String]| -> Option<(String, String, String)> {
        reg.find_action(id.first()?, id.get(1)?)
    };
    let keys_of = |reg: &Registry, id: &[String], default: bool| -> Vec<Seq> {
        found(reg, id)
            .and_then(|a| {
                reg.shortcut(&a).map(|s| {
                    if default {
                        s.defaults.clone()
                    } else {
                        reg.keys(s)
                    }
                })
            })
            .unwrap_or_default()
    };
    let member = call.member.as_deref().unwrap_or("");
    let r = match member {
        "allComponents" => reply(vec![Value::Array(
            "o".into(),
            reg.components
                .iter()
                .map(|c| Value::Path(c.dbus_path()))
                .collect(),
        )]),
        "allMainComponents" => reply(vec![Value::Array(
            "as".into(),
            reg.components
                .iter()
                .map(|c| {
                    strs(vec![
                        c.unique.clone(),
                        c.friendly_name().to_owned(),
                        String::new(),
                        String::new(),
                    ])
                })
                .collect(),
        )]),
        "allActionsForComponent" => {
            let id = id();
            let list = reg
                .component(id.first().map(String::as_str).unwrap_or(""))
                .and_then(|c| c.context("default").map(|x| (c, x)))
                .map(|(c, x)| {
                    x.shortcuts
                        .iter()
                        .filter(|s| !s.fresh)
                        .map(|s| {
                            strs(vec![
                                c.unique.clone(),
                                s.unique.clone(),
                                c.friendly_name().to_owned(),
                                s.friendly.clone(),
                            ])
                        })
                        .collect()
                })
                .unwrap_or_default();
            reply(vec![Value::Array("as".into(), list)])
        }
        "action" | "actionList" => {
            let key = if member == "action" {
                b.first().and_then(int).map(|k| vec![k]).unwrap_or_default()
            } else {
                b.first().map(parse_seq).unwrap_or_default()
            };
            let found = reg.action_for_key(&key).map(|(c, _, s)| {
                vec![
                    c.unique.clone(),
                    s.unique.clone(),
                    c.friendly_name().to_owned(),
                    s.friendly.clone(),
                ]
            });
            reply(vec![strs(found.unwrap_or_default())])
        }
        "getComponent" => {
            let name = arg_str(call, 0);
            match reg.component(&name) {
                Some(c) => reply(vec![Value::Path(c.dbus_path())]),
                None => Message::error(
                    call,
                    "org.kde.kglobalaccel.NoSuchComponent",
                    &format!("The component '{name}' doesn't exist."),
                ),
            }
        }
        "shortcut" => reply(vec![firsts(&keys_of(reg, &id(), false))]),
        "defaultShortcut" => reply(vec![firsts(&keys_of(reg, &id(), true))]),
        "shortcutKeys" => reply(vec![seqs_value(&keys_of(reg, &id(), false))]),
        "defaultShortcutKeys" => reply(vec![seqs_value(&keys_of(reg, &id(), true))]),
        "setShortcut" | "setShortcutKeys" => {
            let flags = b.get(2).and_then(Value::as_u32).unwrap_or(0);
            let keys = if member == "setShortcut" {
                parse_ints(b.get(1))
            } else {
                parse_seqs(b.get(1))
            };
            let out = reg.set_shortcut_keys(&id(), &keys, flags);
            reply(vec![if member == "setShortcut" {
                firsts(&out)
            } else {
                seqs_value(&out)
            }])
        }
        "setForeignShortcut" | "setForeignShortcutKeys" => {
            let id = id();
            let keys = if member == "setForeignShortcut" {
                parse_ints(b.get(1))
            } else {
                parse_seqs(b.get(1))
            };
            let mut out = vec![reply(vec![])];
            if let Some(new) = reg.set_foreign_shortcut_keys(&id, &keys) {
                out.push(Message::signal(
                    PATH,
                    IFACE,
                    "yourShortcutsChanged",
                    vec![strs(id), seqs_value(&new)],
                ));
            }
            return out;
        }
        "setInactive" => {
            reg.set_inactive(&id());
            reply(vec![])
        }
        "doRegister" => {
            reg.do_register(&id());
            reply(vec![])
        }
        "unRegister" => {
            let id = id();
            if let (Some(c), Some(n)) = (id.first(), id.get(1)) {
                reg.unregister(c, n);
            }
            reply(vec![])
        }
        "unregister" => {
            let ok = reg.unregister(&arg_str(call, 0), &arg_str(call, 1));
            reply(vec![Value::Bool(ok)])
        }
        "activateGlobalShortcutContext" => {
            reg.activate_context(&arg_str(call, 0), &arg_str(call, 1));
            reply(vec![])
        }
        "getGlobalShortcutsByKey" => {
            let key = b.first().and_then(int).map(|k| vec![k]).unwrap_or_default();
            reply(vec![infos(reg, reg.shortcuts_by_key(&key, 0))])
        }
        "globalShortcutsByKey" => {
            let key = b.first().map(parse_seq).unwrap_or_default();
            let kind = b.get(1).map(|v| match v {
                Value::Struct(f) => f.first().and_then(int).unwrap_or(0) as i32,
                other => int(other).unwrap_or(0) as i32,
            });
            reply(vec![infos(
                reg,
                reg.shortcuts_by_key(&key, kind.unwrap_or(0)),
            )])
        }
        "isGlobalShortcutAvailable" | "globalShortcutAvailable" => {
            let key = if member == "isGlobalShortcutAvailable" {
                b.first().and_then(int).map(|k| vec![k]).unwrap_or_default()
            } else {
                b.first().map(parse_seq).unwrap_or_default()
            };
            reply(vec![Value::Bool(reg.available(&key, &arg_str(call, 1)))])
        }
        "blockGlobalShortcuts" => {
            reg.block(matches!(b.first(), Some(Value::Bool(true))));
            reply(vec![])
        }
        "setInverseShortcutActions" => {
            let flags = b.get(3).and_then(Value::as_u32).unwrap_or(0);
            let ok = reg.set_inverse(
                &arg_str(call, 0),
                &arg_str(call, 1),
                &arg_str(call, 2),
                flags,
            );
            reply(vec![Value::Bool(ok)])
        }
        _ => unknown_method(call),
    };
    vec![r]
}

fn component_call(reg: &mut Registry, comp: &str, call: &Message) -> Message {
    let reply = |body: Vec<Value>| Message::reply_to(call, body);
    let ctx = call
        .body
        .first()
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    match call.member.as_deref().unwrap_or("") {
        "cleanUp" => reply(vec![Value::Bool(reg.clean_up(comp))]),
        "isActive" => reply(vec![Value::Bool(
            reg.component(comp).is_some_and(Component::is_active),
        )]),
        "shortcutNames" => {
            let names = reg
                .component(comp)
                .and_then(|c| c.context(&ctx))
                .map(|x| x.shortcuts.iter().map(|s| s.unique.clone()).collect())
                .unwrap_or_default();
            reply(vec![strs(names)])
        }
        "allShortcutInfos" => {
            let Some(c) = reg.component(comp) else {
                return reply(vec![infos(reg, [])]);
            };
            let items: Vec<_> = c
                .context(&ctx)
                .map(|x| x.shortcuts.iter().map(|s| (c, x, s)).collect())
                .unwrap_or_default();
            reply(vec![infos(reg, items)])
        }
        "getShortcutContexts" => reply(vec![strs(
            reg.component(comp)
                .map(|c| c.contexts.iter().map(|x| x.unique.clone()).collect())
                .unwrap_or_default(),
        )]),
        "invokeShortcut" => {
            let name = arg_str(call, 0);
            let ctx = call.body.get(1).and_then(Value::as_str);
            reg.invoke(comp, &name, ctx);
            reply(vec![])
        }
        _ => unknown_method(call),
    }
}

fn method(name: &str, args: &[(&str, &str, &str)]) -> String {
    let args: String = args
        .iter()
        .map(|(n, t, d)| format!("<arg name=\"{n}\" type=\"{t}\" direction=\"{d}\"/>"))
        .collect();
    format!("<method name=\"{name}\">{args}</method>")
}

fn signal(name: &str, args: &[(&str, &str)]) -> String {
    let args: String = args
        .iter()
        .map(|(n, t)| format!("<arg name=\"{n}\" type=\"{t}\"/>"))
        .collect();
    format!("<signal name=\"{name}\">{args}</signal>")
}

const STANDARD: &str = "<interface name=\"org.freedesktop.DBus.Introspectable\"><method name=\"Introspect\"><arg name=\"xml\" type=\"s\" direction=\"out\"/></method></interface>\
<interface name=\"org.freedesktop.DBus.Peer\"><method name=\"Ping\"/><method name=\"GetMachineId\"><arg name=\"id\" type=\"s\" direction=\"out\"/></method></interface>";

fn main_xml() -> String {
    let (i, o) = ("in", "out");
    let m = [
        method("allComponents", &[("", "ao", o)]),
        method("allMainComponents", &[("", "aas", o)]),
        method(
            "allActionsForComponent",
            &[("actionId", "as", i), ("", "aas", o)],
        ),
        method("action", &[("key", "i", i), ("", "as", o)]),
        method("actionList", &[("key", "(ai)", i), ("", "as", o)]),
        method("getComponent", &[("componentUnique", "s", i), ("", "o", o)]),
        method("shortcut", &[("actionId", "as", i), ("", "ai", o)]),
        method("defaultShortcut", &[("actionId", "as", i), ("", "ai", o)]),
        method("shortcutKeys", &[("actionId", "as", i), ("", "a(ai)", o)]),
        method(
            "defaultShortcutKeys",
            &[("actionId", "as", i), ("", "a(ai)", o)],
        ),
        method(
            "setShortcut",
            &[
                ("actionId", "as", i),
                ("keys", "ai", i),
                ("flags", "u", i),
                ("", "ai", o),
            ],
        ),
        method(
            "setShortcutKeys",
            &[
                ("actionId", "as", i),
                ("keys", "a(ai)", i),
                ("flags", "u", i),
                ("", "a(ai)", o),
            ],
        ),
        method(
            "setForeignShortcut",
            &[("actionId", "as", i), ("keys", "ai", i)],
        ),
        method(
            "setForeignShortcutKeys",
            &[("actionId", "as", i), ("keys", "a(ai)", i)],
        ),
        method("setInactive", &[("actionId", "as", i)]),
        method("doRegister", &[("actionId", "as", i)]),
        method("unRegister", &[("actionId", "as", i)]),
        method(
            "unregister",
            &[
                ("componentUnique", "s", i),
                ("shortcutUnique", "s", i),
                ("", "b", o),
            ],
        ),
        method(
            "activateGlobalShortcutContext",
            &[("component", "s", i), ("context", "s", i)],
        ),
        method(
            "getGlobalShortcutsByKey",
            &[("key", "i", i), ("", "a(ssssssaiai)", o)],
        ),
        method(
            "globalShortcutsByKey",
            &[
                ("key", "(ai)", i),
                ("matchType", "(i)", i),
                ("", "a(ssssssaiai)", o),
            ],
        ),
        method(
            "isGlobalShortcutAvailable",
            &[("key", "i", i), ("component", "s", i), ("", "b", o)],
        ),
        method(
            "globalShortcutAvailable",
            &[("key", "(ai)", i), ("component", "s", i), ("", "b", o)],
        ),
        method("blockGlobalShortcuts", &[("block", "b", i)]),
        method(
            "setInverseShortcutActions",
            &[
                ("componentUnique", "s", i),
                ("forwardActionUnique", "s", i),
                ("backwardActionUnique", "s", i),
                ("flags", "u", i),
                ("", "b", o),
            ],
        ),
        signal(
            "yourShortcutGotChanged",
            &[("actionId", "as"), ("newKeys", "ai")],
        ),
        signal(
            "yourShortcutsChanged",
            &[("actionId", "as"), ("newKeys", "a(ai)")],
        ),
    ];
    format!(
        "<node><interface name=\"{IFACE}\">{}</interface>{STANDARD}</node>",
        m.concat()
    )
}

fn component_xml() -> String {
    let (i, o) = ("in", "out");
    let key = [
        ("componentUnique", "s"),
        ("actionUnique", "s"),
        ("timestamp", "x"),
    ];
    let m = [
        "<property name=\"friendlyName\" type=\"s\" access=\"read\"/><property name=\"uniqueName\" type=\"s\" access=\"read\"/>".to_owned(),
        signal("globalShortcutPressed", &key),
        signal("globalShortcutRepeated", &key),
        signal("globalShortcutReleased", &key),
        method("cleanUp", &[("", "b", o)]),
        method("isActive", &[("", "b", o)]),
        // Qt exports a default argument as a second overload, after the
        // full one; both are listed as kglobalacceld's are.
        method("shortcutNames", &[("context", "s", i), ("", "as", o)]),
        method("shortcutNames", &[("", "as", o)]),
        method("allShortcutInfos", &[("context", "s", i), ("", "a(ssssssaiai)", o)]),
        method("allShortcutInfos", &[("", "a(ssssssaiai)", o)]),
        method("getShortcutContexts", &[("", "as", o)]),
        method("invokeShortcut", &[("actionName", "s", i), ("context", "s", i)]),
        method("invokeShortcut", &[("actionName", "s", i)]),
    ];
    format!(
        "<node><interface name=\"{COMPONENT}\">{}</interface>\
         <interface name=\"org.freedesktop.DBus.Properties\"><method name=\"Get\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"out\"/></method>\
         <method name=\"GetAll\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"values\" type=\"a{{sv}}\" direction=\"out\"/></method></interface>{STANDARD}</node>",
        m.concat()
    )
}
