//! `com.canonical.dbusmenu`: an application's menu, fetched when it opens
//! and drawn by the shell (the specification is the `dbus-menu.xml` that
//! libdbusmenu ships; KDE's importer is the reference behaviour).
//!
//! The layout is fetched whole (`GetLayout(0, -1, [])`) after
//! `AboutToShow(0)`. Submenus open in place (drill-down) after their own
//! `AboutToShow`. Nothing is subscribed while the menu is closed (B2).

use crate::bus::{self, Bus};
use crate::widget::Msg;
use crate::widgets::system_tray::ItemView;
use crate::widgets::system_tray::cell::Cell as PressCell;
use std::collections::HashMap;
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use zbus::zvariant::{OwnedValue, Value};

pub const MENU_IFACE: &str = "com.canonical.dbusmenu";

/// How a toggle item draws its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    None,
    Check(bool),
    Radio(bool),
}

/// One menu entry and its children.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub id: i32,
    pub label: String,
    pub separator: bool,
    pub enabled: bool,
    pub visible: bool,
    pub icon_name: String,
    /// PNG bytes (`icon-data`).
    pub icon_data: Vec<u8>,
    pub toggle: Toggle,
    pub submenu: bool,
    pub shortcut: String,
    pub children: Vec<Node>,
}

impl Node {
    pub fn find(&self, id: i32) -> Option<&Node> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
    }

    pub fn find_mut(&mut self, id: i32) -> Option<&mut Node> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter_mut().find_map(|c| c.find_mut(id))
    }

    /// The visible children, with separators at the ends and doubled
    /// separators dropped, as Qt's menus show them.
    pub fn shown(&self) -> Vec<&Node> {
        let mut out: Vec<&Node> = Vec::new();
        for c in self.children.iter().filter(|c| c.visible) {
            if c.separator && out.last().is_none_or(|l| l.separator) {
                continue;
            }
            out.push(c);
        }
        while out.last().is_some_and(|l| l.separator) {
            out.pop();
        }
        out
    }
}

/// The label without mnemonic underscores (`_File` → `File`, `__` → `_`).
pub fn strip_mnemonic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                out.push('_');
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unwrap_value<'a, 'b>(v: &'b Value<'a>) -> &'b Value<'a> {
    match v {
        Value::Value(inner) => unwrap_value(inner),
        other => other,
    }
}

/// Parses a `(ia{sv}av)` layout node held in a variant (a child).
pub fn parse_node(v: &Value) -> Option<Node> {
    let Value::Structure(s) = unwrap_value(v) else {
        return None;
    };
    let f = s.fields();
    let id = match f.first().map(unwrap_value) {
        Some(Value::I32(i)) => *i,
        _ => return None,
    };
    let props: Vec<(String, &Value)> = match f.get(1).map(unwrap_value) {
        Some(Value::Dict(d)) => d
            .iter()
            .filter_map(|(k, v)| match k {
                Value::Str(s) => Some((s.to_string(), v)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let children: &[Value] = match f.get(2).map(unwrap_value) {
        Some(Value::Array(a)) => a.inner(),
        _ => &[],
    };
    Some(node_from(
        id,
        props.iter().map(|(k, v)| (k.as_str(), *v)),
        children.iter(),
    ))
}

/// A node from its id, properties and children (variants of nodes).
pub fn node_from<'a>(
    id: i32,
    props: impl Iterator<Item = (&'a str, &'a Value<'a>)>,
    children: impl Iterator<Item = &'a Value<'a>>,
) -> Node {
    let mut node = Node {
        id,
        label: String::new(),
        separator: false,
        enabled: true,
        visible: true,
        icon_name: String::new(),
        icon_data: Vec::new(),
        toggle: Toggle::None,
        submenu: false,
        shortcut: String::new(),
        children: Vec::new(),
    };
    apply_props(&mut node, props);
    node.children = children.filter_map(parse_node).collect();
    if !node.children.is_empty() {
        node.submenu = true;
    }
    node
}

/// Applies item properties (from a layout or `ItemsPropertiesUpdated`).
pub fn apply_props<'a>(node: &mut Node, props: impl Iterator<Item = (&'a str, &'a Value<'a>)>) {
    let mut toggle_type = match node.toggle {
        Toggle::Check(_) => "checkmark",
        Toggle::Radio(_) => "radio",
        Toggle::None => "",
    };
    let mut toggle_state = matches!(node.toggle, Toggle::Check(true) | Toggle::Radio(true));
    for (k, v) in props {
        let v = unwrap_value(v);
        match (k, v) {
            ("label", Value::Str(s)) => node.label = strip_mnemonic(s),
            ("type", Value::Str(s)) => node.separator = s.as_str() == "separator",
            ("enabled", Value::Bool(b)) => node.enabled = *b,
            ("visible", Value::Bool(b)) => node.visible = *b,
            ("icon-name", Value::Str(s)) => node.icon_name = s.to_string(),
            ("icon-data", Value::Array(a)) => {
                node.icon_data = a
                    .inner()
                    .iter()
                    .filter_map(|b| match b {
                        Value::U8(x) => Some(*x),
                        _ => None,
                    })
                    .collect()
            }
            ("toggle-type", Value::Str(s)) => {
                toggle_type = match s.as_str() {
                    "checkmark" => "checkmark",
                    "radio" => "radio",
                    _ => "",
                }
            }
            ("toggle-state", Value::I32(i)) => toggle_state = *i == 1,
            ("children-display", Value::Str(s)) => node.submenu = s.as_str() == "submenu",
            ("shortcut", Value::Array(a)) => node.shortcut = shortcut_text(a.inner()),
            _ => {}
        }
    }
    node.toggle = match toggle_type {
        "checkmark" => Toggle::Check(toggle_state),
        "radio" => Toggle::Radio(toggle_state),
        _ => Toggle::None,
    };
}

/// `aas` key sequences (`[["Control", "q"]]`) as `Ctrl+Q`.
fn shortcut_text(seqs: &[Value]) -> String {
    let mut parts = Vec::new();
    for s in seqs {
        if let Value::Array(keys) = unwrap_value(s) {
            let keys: Vec<String> = keys
                .inner()
                .iter()
                .filter_map(|k| match k {
                    Value::Str(s) => Some(match s.as_str() {
                        "Control" => "Ctrl".to_owned(),
                        "Super" => "Meta".to_owned(),
                        k if k.len() == 1 => k.to_uppercase(),
                        k => k.to_owned(),
                    }),
                    _ => None,
                })
                .collect();
            parts.push(keys.join("+"));
        }
    }
    parts.join(", ")
}

/// What the bus side hands back.
pub enum MenuMsg {
    /// A fresh layout (after opening or `LayoutUpdated`).
    Layout(Node),
    /// `LayoutUpdated` arrived while open: fetch again.
    Changed,
    /// `ItemsPropertiesUpdated`: `(id, properties)` updated, `(id, names)` removed.
    Props(
        Vec<(i32, HashMap<String, OwnedValue>)>,
        Vec<(i32, Vec<String>)>,
    ),
    /// The menu could not be fetched.
    Failed,
}

/// Fetches the layout below `parent` after `AboutToShow(parent)`.
pub async fn fetch(service: String, path: String, parent: i32) -> Option<Node> {
    let conn = bus::connection(Bus::Session).await.ok()?;
    let dest = service.as_str();
    // Whether an update is needed does not matter: the whole layout is
    // fetched either way, once per opening.
    let _ = conn
        .call_method(
            Some(dest),
            path.as_str(),
            Some(MENU_IFACE),
            "AboutToShow",
            &(parent,),
        )
        .await;
    let reply = conn
        .call_method(
            Some(dest),
            path.as_str(),
            Some(MENU_IFACE),
            "GetLayout",
            &(parent, -1i32, Vec::<String>::new()),
        )
        .await
        .ok()?;
    let body = reply.body();
    type Raw = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
    let (_revision, (id, props, children)): (u32, Raw) = body.deserialize().ok()?;
    Some(node_from(
        id,
        props.iter().map(|(k, v)| (k.as_str(), &**v)),
        children.iter().map(|c| &**c),
    ))
}

/// Sends a menu event (`clicked`, `opened`, `closed`), fire and forget.
pub fn event(service: &str, path: &str, id: i32, kind: &'static str) {
    let timestamp = 0u32;
    bus::call_noreply(
        Bus::Session,
        service.to_owned(),
        path.to_owned(),
        MENU_IFACE,
        "Event",
        (id, kind, Value::I32(0), timestamp),
    );
}

/// What a press in the menu means (the item's own message).
#[derive(Clone, Copy, Debug)]
pub enum MenuPress {
    Item(i32),
    Back,
}

/// The rows of `node`'s children, as the popup shows them.
pub fn view(root: &Node, open: &[i32], v: &ItemView) -> Element<Msg> {
    let node = open.last().and_then(|&id| root.find(id)).unwrap_or(root);
    let fg = crate::theme::color(v.palette.text);
    let muted = crate::theme::color(v.palette.text_inactive);
    let mut rows: Vec<Element<Msg>> = Vec::new();
    if !open.is_empty() {
        let back = button(
            row![
                icon(IconKind::ChevronLeft).size(14.0),
                text(node.label.clone()).bold()
            ]
            .gap(6.0)
            .align(Align::Center),
        )
        .ghost()
        .padding((6.0, 4.0))
        .on_press(v.msg(MenuPress::Back));
        rows.push(Element::new(back).fill_width());
        rows.push(hdivider().into());
    }
    for c in node.shown() {
        if c.separator {
            rows.push(Element::new(container(hdivider()).padding((0.0, 4.0))).fill_width());
            continue;
        }
        let mark: Element<Msg> = match c.toggle {
            Toggle::Check(true) => icon(IconKind::Check).size(14.0).color(fg).into(),
            Toggle::Radio(true) => icon(IconKind::Circle).size(10.0).color(fg).into(),
            _ => gap(14.0),
        };
        let pic: Element<Msg> = menu_icon(c)
            .map(|i| {
                Element::new(image(&i))
                    .width(Length::Px(16.0))
                    .height(Length::Px(16.0))
            })
            .unwrap_or_else(|| gap(16.0));
        let label = text(c.label.clone()).color(if c.enabled { fg } else { muted });
        let mut line = row![mark, pic, Element::new(label).fill_width()]
            .gap(8.0)
            .align(Align::Center);
        if !c.shortcut.is_empty() {
            line = line.push(text(c.shortcut.clone()).size(12.0).color(muted));
        }
        if c.submenu {
            line = line.push(icon(IconKind::ChevronRight).size(14.0).color(muted));
        }
        let line = row![gap(6.0), Element::new(line).fill_width(), gap(6.0)].align(Align::Center);
        let mut cell = PressCell::new(Element::new(line).fill_width()).highlight(fg, 4.0);
        if c.enabled {
            let (addr, id) = (v.addr(), c.id);
            cell = cell.on_press(move |_| addr.msg(MenuPress::Item(id)));
        } else {
            cell = cell.plain();
        }
        rows.push(cell.el().fill_width().height(Length::Px(ROW_H)));
    }
    Element::new(scroll(Element::new(column(rows)).fill_width())).fill()
}

const ROW_H: f32 = 28.0;
const SEP_H: f32 = 9.0;

/// The popup size for `node`'s children (rows plus the card's padding).
pub fn size(root: &Node, open: &[i32]) -> (f32, f32) {
    let node = open.last().and_then(|&id| root.find(id)).unwrap_or(root);
    let shown = node.shown();
    let mut h = 16.0;
    if !open.is_empty() {
        h += ROW_H + 1.0;
    }
    let mut longest = 0usize;
    for c in &shown {
        if c.separator {
            h += SEP_H;
        } else {
            h += ROW_H;
            longest = longest.max(c.label.chars().count() + c.shortcut.chars().count() + 2);
        }
    }
    let w = (longest as f32 * 7.2 + 96.0).clamp(180.0, 480.0);
    (w, h.clamp(48.0, 640.0))
}

fn menu_icon(n: &Node) -> Option<Image> {
    if !n.icon_data.is_empty() {
        return Image::from_png(&n.icon_data).ok();
    }
    crate::widgets::system_tray::icon::themed(&n.icon_name, 16, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Array, Dict, Signature, Structure, StructureBuilder};

    fn node(
        id: i32,
        props: &[(&'static str, Value<'static>)],
        children: Vec<Value<'static>>,
    ) -> Value<'static> {
        let mut d = Dict::new(&Signature::Str, &Signature::Variant);
        for (k, v) in props {
            d.append(Value::from(*k), Value::Value(Box::new(v.clone())))
                .unwrap();
        }
        let mut a = Array::new(&Signature::Variant);
        for c in children {
            a.append(Value::Value(Box::new(c))).unwrap();
        }
        let s: Structure = StructureBuilder::new()
            .add_field(id)
            .append_field(Value::Dict(d))
            .append_field(Value::Array(a))
            .build()
            .unwrap();
        Value::Structure(s)
    }

    #[test]
    fn layouts_parse_with_kde_defaults() {
        let quit = node(
            3,
            &[
                ("label", Value::from("_Quit")),
                ("shortcut", {
                    let mut outer = Array::new(&Signature::Array(Signature::Str.into()));
                    let mut keys = Array::new(&Signature::Str);
                    keys.append(Value::from("Control")).unwrap();
                    keys.append(Value::from("q")).unwrap();
                    outer.append(Value::Array(keys)).unwrap();
                    Value::Array(outer)
                }),
            ],
            vec![],
        );
        let sep = node(2, &[("type", Value::from("separator"))], vec![]);
        let check = node(
            1,
            &[
                ("label", Value::from("Show __all")),
                ("toggle-type", Value::from("checkmark")),
                ("toggle-state", Value::I32(1)),
            ],
            vec![],
        );
        let hidden = node(4, &[("visible", Value::Bool(false))], vec![]);
        let root = node(
            0,
            &[("children-display", Value::from("submenu"))],
            vec![sep.clone(), check, sep, hidden, quit],
        );
        let n = parse_node(&root).unwrap();
        assert!(n.submenu);
        let shown = n.shown();
        assert_eq!(shown.len(), 3, "leading separator and hidden item dropped");
        assert_eq!(shown[0].label, "Show _all");
        assert_eq!(shown[0].toggle, Toggle::Check(true));
        assert!(shown[1].separator);
        assert_eq!(shown[2].label, "Quit");
        assert_eq!(shown[2].shortcut, "Ctrl+Q");
        assert!(shown[2].enabled && !shown[2].submenu);
        assert_eq!(n.find(3).map(|q| q.id), Some(3));
        let (w, h) = size(&n, &[]);
        assert!((180.0..=480.0).contains(&w));
        assert_eq!(h, 16.0 + 2.0 * ROW_H + SEP_H);
    }
}
