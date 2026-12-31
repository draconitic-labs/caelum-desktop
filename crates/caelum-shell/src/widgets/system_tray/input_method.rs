//! `input_method`: shows and switches the input method of Fcitx 5 (its
//! `org.fcitx.Fcitx.Controller1` interface) or IBus (its `ibus` command),
//! whichever runs; otherwise an empty state. Both are followed by name
//! owner changes, so nothing wakes while neither runs, and the list is
//! read only when the popup opens.

use super::icon::Icon;
use super::{Category, ItemContext, ItemCx, ItemProxy, ItemView, Status, TrayItem};
use crate::bus::{self, Bus, Task};
use crate::widget::Msg;
use std::any::Any;
use std::collections::HashMap;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

const FCITX: &str = "org.fcitx.Fcitx5";
const FCITX_PATH: &str = "/controller";
const FCITX_IFACE: &str = "org.fcitx.Fcitx.Controller1";
const IBUS: &str = "org.freedesktop.IBus";

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(InputMethod::default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Fcitx,
    Ibus,
}

/// One input method: id and the name to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Im {
    pub id: String,
    pub name: String,
}

#[derive(Default)]
pub struct InputMethod {
    fcitx: bool,
    ibus: bool,
    current: String,
    ims: Vec<Im>,
    tasks: Vec<Task<()>>,
    proxy: Option<ItemProxy>,
}

enum IMsg {
    Present(Engine, bool),
    State(String, Vec<Im>),
    Pick(String),
}

impl InputMethod {
    fn engine(&self) -> Option<Engine> {
        if self.fcitx {
            Some(Engine::Fcitx)
        } else if self.ibus {
            Some(Engine::Ibus)
        } else {
            None
        }
    }

    fn refresh(&mut self, cx: &mut ItemCx) {
        let Some(p) = self.proxy.clone() else { return };
        match self.engine() {
            Some(Engine::Fcitx) => {
                bus::run(fcitx_state(), move |s| {
                    if let Some((cur, ims)) = s {
                        p.send(IMsg::State(cur, ims));
                    }
                })
                .detach();
            }
            Some(Engine::Ibus) => cx.spawn(|| {
                let (cur, ims) = ibus_state();
                IMsg::State(cur, ims)
            }),
            None => {}
        }
    }
}

/// The current group's input methods with their names, and the current one.
async fn fcitx_state() -> Option<(String, Vec<Im>)> {
    let conn = bus::connection(Bus::Session).await.ok()?;
    let call = |method: &'static str| {
        let conn = conn.clone();
        async move {
            conn.call_method(Some(FCITX), FCITX_PATH, Some(FCITX_IFACE), method, &())
                .await
                .ok()
        }
    };
    let group: String = call("CurrentInputMethodGroup")
        .await?
        .body()
        .deserialize()
        .ok()?;
    let info = conn
        .call_method(
            Some(FCITX),
            FCITX_PATH,
            Some(FCITX_IFACE),
            "InputMethodGroupInfo",
            &(group.as_str(),),
        )
        .await
        .ok()?;
    let (_layout, items): (String, Vec<(String, String)>) = info.body().deserialize().ok()?;
    // uniqueName, name, nativeName, icon, label, languageCode, configurable.
    type Entry = (String, String, String, String, String, String, bool);
    let names: HashMap<String, String> = match call("AvailableInputMethods").await {
        Some(m) => m
            .body()
            .deserialize::<Vec<Entry>>()
            .map(|v| v.into_iter().map(|e| (e.0, e.1)).collect())
            .unwrap_or_default(),
        None => HashMap::new(),
    };
    let current: String = call("CurrentInputMethod")
        .await?
        .body()
        .deserialize()
        .ok()?;
    let ims = items
        .into_iter()
        .map(|(id, _)| Im {
            name: names.get(&id).cloned().unwrap_or_else(|| id.clone()),
            id,
        })
        .collect();
    Some((current, ims))
}

/// IBus's preloaded engines and the current one, from its own tools.
fn ibus_state() -> (String, Vec<Im>) {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let current = run("ibus", &["engine"]);
    let list = run(
        "gsettings",
        &["get", "org.freedesktop.ibus.general", "preload-engines"],
    );
    (current, parse_gvariant_strings(&list))
}

/// `['xkb:us::eng', 'anthy']` (gsettings' print format) as engines.
pub fn parse_gvariant_strings(s: &str) -> Vec<Im> {
    s.split('\'')
        .skip(1)
        .step_by(2)
        .filter(|e| !e.is_empty())
        .map(|e| Im {
            id: e.to_owned(),
            name: e.to_owned(),
        })
        .collect()
}

impl TrayItem for InputMethod {
    fn title(&self) -> String {
        "Input Method".to_owned()
    }

    fn icon(&self) -> Icon {
        Icon::name("input-keyboard-symbolic")
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        if self.engine().is_some() {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<super::Tooltip> {
        let cur = self
            .ims
            .iter()
            .find(|i| i.id == self.current)
            .map(|i| i.name.clone());
        Some(super::Tooltip {
            title: self.title(),
            text: cur.unwrap_or_else(|| match self.engine() {
                Some(_) => String::new(),
                None => "No input method is running".to_owned(),
            }),
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        self.proxy = Some(cx.proxy());
        for (name, engine) in [(FCITX, Engine::Fcitx), (IBUS, Engine::Ibus)] {
            let p = cx.proxy();
            self.tasks
                .push(bus::watch_name(Bus::Session, name, move |owner| {
                    p.send(IMsg::Present(engine, owner.is_some()))
                }));
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        self.refresh(cx);
        cx.toggle_popup();
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(m) = msg.downcast_ref::<IMsg>() else {
            return;
        };
        match m {
            IMsg::Present(e, here) => {
                match e {
                    Engine::Fcitx => self.fcitx = *here,
                    Engine::Ibus => self.ibus = *here,
                }
                if self.engine().is_none() {
                    self.ims.clear();
                    self.current.clear();
                } else {
                    self.refresh(cx);
                }
            }
            IMsg::State(cur, ims) => {
                self.current = cur.clone();
                self.ims = ims.clone();
            }
            IMsg::Pick(id) => {
                match self.engine() {
                    Some(Engine::Fcitx) => bus::call_noreply(
                        Bus::Session,
                        FCITX.to_owned(),
                        FCITX_PATH.to_owned(),
                        FCITX_IFACE,
                        "SetCurrentIM",
                        (id.clone(),),
                    ),
                    Some(Engine::Ibus) => {
                        let id = id.clone();
                        cx.spawn(move || {
                            let _ = std::process::Command::new("ibus")
                                .args(["engine", &id])
                                .status();
                            let (cur, ims) = ibus_state();
                            IMsg::State(cur, ims)
                        });
                    }
                    None => {}
                }
                self.current = id.clone();
                cx.close_popup();
            }
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let fg = crate::theme::color(v.palette.text);
        let muted = crate::theme::color(v.palette.text_inactive);
        let Some(engine) = self.engine() else {
            return Some(
                Element::new(
                    column(vec![
                        text("No input method is running")
                            .semibold()
                            .color(fg)
                            .into(),
                        text("Start Fcitx 5 or IBus to switch input methods here.")
                            .color(muted)
                            .into(),
                    ])
                    .gap(8.0)
                    .align(Align::Center),
                )
                .center()
                .fill(),
            );
        };
        let title = match engine {
            Engine::Fcitx => "Fcitx 5",
            Engine::Ibus => "IBus",
        };
        let mut rows: Vec<Element<Msg>> = vec![text(title).semibold().color(fg).into()];
        for im in &self.ims {
            let mark: Element<Msg> = if im.id == self.current {
                icon(IconKind::Check).size(14.0).color(fg).into()
            } else {
                gap(14.0)
            };
            let b = button(
                row![mark, text(im.name.clone()).color(fg)]
                    .gap(8.0)
                    .align(Align::Center),
            )
            .ghost()
            .padding((8.0, 4.0))
            .on_press(v.msg(IMsg::Pick(im.id.clone())));
            rows.push(b.into());
        }
        if self.ims.is_empty() {
            rows.push(text("Reading input methods…").color(muted).into());
        }
        Some(Element::new(scroll(Element::new(column(rows).gap(2.0)).fill_width())).fill())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gsettings_lists_parse() {
        let v = parse_gvariant_strings("['xkb:us::eng', 'anthy']");
        let ids: Vec<&str> = v.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["xkb:us::eng", "anthy"]);
        assert!(parse_gvariant_strings("@as []").is_empty());
    }
}
