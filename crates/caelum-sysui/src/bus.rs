//! Bus addresses and the replies every service needs.

use wisp::dbus::{Message, Value};

/// The system bus: `$DBUS_SYSTEM_BUS_ADDRESS`, or the standard socket.
pub fn system_address() -> String {
    std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .unwrap_or_else(|_| "unix:path=/run/dbus/system_bus_socket".to_owned())
}

/// The session bus: `$DBUS_SESSION_BUS_ADDRESS`, or `$XDG_RUNTIME_DIR/bus`.
pub fn session_address() -> String {
    std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_else(|_| {
        format!(
            "unix:path={}/bus",
            caelum_config::paths::runtime_dir().display()
        )
    })
}

pub const DBUS: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";
pub const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// A call to the bus daemon itself.
pub fn bus_call(member: &str, body: Vec<Value>) -> Message {
    Message::call(DBUS, DBUS_PATH, DBUS, member, body)
}

/// `error` reply for a method this object does not have.
pub fn unknown_method(call: &Message) -> Message {
    let what = format!(
        "no method {}.{} on {}",
        call.interface.as_deref().unwrap_or(""),
        call.member.as_deref().unwrap_or(""),
        call.path.as_deref().unwrap_or("")
    );
    Message::error(call, "org.freedesktop.DBus.Error.UnknownMethod", &what)
}

/// Answers `org.freedesktop.DBus.Properties.Get`/`GetAll`/`Set` for an object
/// whose read-only properties are `props(interface)`; `None` if `call` is not
/// a Properties call.
pub fn properties_reply(
    call: &Message,
    props: impl Fn(&str) -> Vec<(&'static str, Value)>,
) -> Option<Message> {
    if call.interface.as_deref() != Some(PROPERTIES) {
        return None;
    }
    let iface = call.body.first().and_then(Value::as_str).unwrap_or("");
    Some(match call.member.as_deref() {
        Some("GetAll") => Message::reply_to(call, vec![Value::dict_sv(props(iface))]),
        Some("Get") => {
            let name = call.body.get(1).and_then(Value::as_str).unwrap_or("");
            match props(iface).into_iter().find(|(k, _)| *k == name) {
                Some((_, v)) => Message::reply_to(call, vec![Value::variant(v)]),
                None => Message::error(
                    call,
                    "org.freedesktop.DBus.Error.UnknownProperty",
                    &format!("no property {iface}.{name}"),
                ),
            }
        }
        Some("Set") => Message::error(
            call,
            "org.freedesktop.DBus.Error.PropertyReadOnly",
            "properties are read-only",
        ),
        _ => unknown_method(call),
    })
}

/// Answers `Introspect` with `xml` (a `<node>` document); `None` otherwise.
pub fn introspect_reply(call: &Message, xml: &str) -> Option<Message> {
    (call.interface.as_deref() == Some(INTROSPECTABLE)
        && call.member.as_deref() == Some("Introspect"))
    .then(|| Message::reply_to(call, vec![Value::str(xml)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties() {
        let props = |iface: &str| {
            if iface == "a.B" {
                vec![("version", Value::U32(3))]
            } else {
                vec![]
            }
        };
        let get = Message::call(
            "x",
            "/p",
            PROPERTIES,
            "Get",
            vec![Value::str("a.B"), Value::str("version")],
        );
        let r = properties_reply(&get, props).unwrap();
        assert_eq!(r.body, vec![Value::variant(Value::U32(3))]);
        let all = Message::call("x", "/p", PROPERTIES, "GetAll", vec![Value::str("a.B")]);
        assert_eq!(
            properties_reply(&all, props).unwrap().body[0].get("version"),
            Some(&Value::U32(3))
        );
        let missing = Message::call(
            "x",
            "/p",
            PROPERTIES,
            "Get",
            vec![Value::str("a.B"), Value::str("nope")],
        );
        assert!(
            properties_reply(&missing, props)
                .unwrap()
                .error_name
                .is_some()
        );
        let other = Message::call("x", "/p", "a.B", "Get", vec![]);
        assert!(properties_reply(&other, props).is_none());
    }
}
