//! `Request::PickArea` and `Request::PickColor`: an on-screen picker drawn
//! by the compositor (a crosshair, and the rectangle being dragged), the
//! cheaper choice over a shell overlay: no surface, no text, no extra
//! client round trip, and the pixel for a colour is read from the capture
//! engine's mirror, which never contains the overlay or the pointer.
//!
//! While picking, the pointer has no client focus (the cursor stays a
//! crosshair) and keys go nowhere; Escape or the right button cancels.
//! Area: press, drag, release (global logical pixels). Colour: click.
//! The answer goes to the IPC connection that asked; if it closes, the pick
//! ends silently. Window and point picks are KWin's interactive selections
//! (`kwin/`): a click or Enter answers the position, Escape or the right
//! button nothing.

use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::{Id, Kind};
use smithay::backend::renderer::utils::CommitCounter;
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::output::Output;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size};

use crate::render::CaelumElement;
use crate::state::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind2 {
    Area,
    Color,
    /// A window, for KWin's `CaptureInteractive(0)` and `queryWindowInfo`.
    Window,
    /// A screen, for `CaptureInteractive(1)`.
    Point,
}

/// Who gets the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    Ipc(u64),
    /// The KWin D-Bus side (`kwin/`), through `kwin_picked`.
    Kwin,
}

#[derive(Debug)]
pub struct Picker {
    kind: Kind2,
    asker: Asker,
    /// Where an area drag started.
    start: Option<Point<f64, Logical>>,
    /// Stable ids, so the damage tracker redraws only what moved.
    ids: [Id; 6],
}

/// Light blue on the user's Abyss theme, premultiplied.
const LINE: [f32; 4] = [0.55, 0.80, 1.0, 1.0];
const FILL_ALPHA: f32 = 0.18;

fn premul(c: [f32; 4], a: f32) -> Color32F {
    Color32F::new(c[0] * a, c[1] * a, c[2] * a, a)
}

fn solid(
    id: &Id,
    rect: Rectangle<i32, Physical>,
    color: Color32F,
) -> Option<CaelumElement<smithay::backend::renderer::gles::GlesRenderer>> {
    if rect.is_empty() {
        return None;
    }
    Some(CaelumElement::from(SolidColorRenderElement::new(
        id.clone(),
        rect,
        CommitCounter::default(),
        color,
        Kind::Unspecified,
    )))
}

/// The overlay on `output` (top first), pushed only into frames that show
/// the pointer.
pub fn push_elements(
    out: &mut Vec<CaelumElement<smithay::backend::renderer::gles::GlesRenderer>>,
    picker: Option<&Picker>,
    pointer: Point<f64, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) {
    let Some(p) = picker else { return };
    let to_phys = |r: Rectangle<f64, Logical>| -> Option<Rectangle<i32, Physical>> {
        let local = Rectangle::new(r.loc - out_geo.loc.to_f64(), r.size);
        local
            .to_physical(scale)
            .to_i32_round()
            .intersection(Rectangle::from_size(
                out_geo.size.to_f64().to_physical(scale).to_i32_round(),
            ))
    };
    let line = premul(LINE, 1.0);
    if let Some(start) = p.start {
        let r = rect_between(start, pointer);
        let w = 2.0 / scale.x;
        let edges = [
            Rectangle::new(r.loc, Size::from((r.size.w, w))),
            Rectangle::new(
                (r.loc.x, r.loc.y + r.size.h - w).into(),
                Size::from((r.size.w, w)),
            ),
            Rectangle::new(r.loc, Size::from((w, r.size.h))),
            Rectangle::new(
                (r.loc.x + r.size.w - w, r.loc.y).into(),
                Size::from((w, r.size.h)),
            ),
        ];
        for (i, e) in edges.into_iter().enumerate() {
            if let Some(e) = to_phys(e).and_then(|e| solid(&p.ids[i], e, line)) {
                out.push(e);
            }
        }
        if let Some(fill) = to_phys(r).and_then(|e| solid(&p.ids[4], e, premul(LINE, FILL_ALPHA))) {
            out.push(fill);
        }
    } else if out_geo.to_f64().contains(pointer) {
        // The crosshair: one line across the output each way.
        let g = out_geo.to_f64();
        let w = 1.0 / scale.x;
        let h_line = Rectangle::new((g.loc.x, pointer.y).into(), Size::from((g.size.w, w)));
        let v_line = Rectangle::new((pointer.x, g.loc.y).into(), Size::from((w, g.size.h)));
        let faint = premul(LINE, 0.6);
        if let Some(e) = to_phys(h_line).and_then(|e| solid(&p.ids[4], e, faint)) {
            out.push(e);
        }
        if let Some(e) = to_phys(v_line).and_then(|e| solid(&p.ids[5], e, faint)) {
            out.push(e);
        }
    }
}

/// The rectangle with corners `a` and `b`.
fn rect_between(a: Point<f64, Logical>, b: Point<f64, Logical>) -> Rectangle<f64, Logical> {
    let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
    let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
    Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into())
}

impl State {
    pub fn picker_active(&self) -> bool {
        self.protocols.picker.is_some()
    }

    /// `Request::PickArea` / `PickColor`, KWin's interactive selections:
    /// starts a pick for `asker`.
    pub fn picker_start(&mut self, asker: Asker, kind: Kind2) -> Result<(), String> {
        if self.is_locked() {
            return Err("the session is locked".into());
        }
        if self.picker_active() {
            return Err("a pick is already running".into());
        }
        self.protocols.picker = Some(Picker {
            kind,
            asker,
            start: None,
            ids: std::array::from_fn(|_| Id::new()),
        });
        self.cursor.status = CursorImageStatus::Named(CursorIcon::Crosshair);
        // Take the pointer from the client under it.
        let pos = self.pointer.current_location();
        self.pointer_motion_to(pos, 0);
        self.queue_redraw_all();
        Ok(())
    }

    /// Ends the pick, answering `event` (None: the asker is gone).
    fn picker_end(&mut self, event: Option<caelum_ipc::Event>) {
        let Some(p) = self.protocols.picker.take() else {
            return;
        };
        if let (Some(e), Asker::Ipc(client)) = (event, p.asker) {
            self.ipc_send_to(client, &e);
            self.ipc_flush();
        }
        self.cursor.status = CursorImageStatus::default_named();
        let pos = self.pointer.current_location();
        self.pointer_motion_to(pos, 0);
        self.queue_redraw_all();
    }

    /// Ends a pick as cancelled (Escape, right button, the session locking).
    pub fn picker_cancel(&mut self) {
        let event = match self.protocols.picker.as_ref().map(|p| p.kind) {
            Some(Kind2::Area) => caelum_ipc::Event::AreaPicked { rect: None },
            Some(Kind2::Color) => caelum_ipc::Event::ColorPicked { color: None },
            Some(Kind2::Window | Kind2::Point) => return self.picker_answer_at(None),
            None => return,
        };
        self.picker_end(Some(event));
    }

    /// Ends a window or point pick with the position chosen (`None`:
    /// cancelled) and hands it to the KWin side.
    fn picker_answer_at(&mut self, at: Option<Point<f64, Logical>>) {
        let asker = self.protocols.picker.as_ref().map(|p| p.asker);
        self.picker_end(None);
        if asker == Some(Asker::Kwin) {
            self.kwin_picked(at);
        }
    }

    /// Hook (an IPC connection closed).
    pub fn picker_client_gone(&mut self, client: u64) {
        if self
            .protocols
            .picker
            .as_ref()
            .is_some_and(|p| p.asker == Asker::Ipc(client))
        {
            self.picker_end(None);
        }
    }

    /// Hook (key filter): while picking every key is kept; Escape cancels,
    /// Enter picks the window or screen under the pointer.
    /// True when the key was taken.
    pub fn picker_key(&mut self, sym: u32, pressed: bool) -> bool {
        use smithay::input::keyboard::keysyms::{KEY_Escape, KEY_KP_Enter, KEY_Return};
        let Some(kind) = self.protocols.picker.as_ref().map(|p| p.kind) else {
            return false;
        };
        if pressed && sym == KEY_Escape {
            self.picker_cancel();
        } else if pressed
            && (sym == KEY_Return || sym == KEY_KP_Enter)
            && matches!(kind, Kind2::Window | Kind2::Point)
        {
            let pos = self.pointer.current_location();
            self.picker_answer_at(Some(pos));
        }
        true
    }

    /// Hook (pointer button): true when the picker took it.
    pub fn picker_button(&mut self, button: u32, pressed: bool) -> bool {
        const LEFT: u32 = 0x110;
        const RIGHT: u32 = 0x111;
        let Some(kind) = self.protocols.picker.as_ref().map(|p| p.kind) else {
            return false;
        };
        let pos = self.pointer.current_location();
        match (kind, button, pressed) {
            (_, RIGHT, true) => self.picker_cancel(),
            (Kind2::Area, LEFT, true) => {
                if let Some(p) = self.protocols.picker.as_mut() {
                    p.start = Some(pos);
                }
            }
            (Kind2::Area, LEFT, false) => {
                let Some(start) = self.protocols.picker.as_ref().and_then(|p| p.start) else {
                    return true;
                };
                let r = rect_between(start, pos).to_i32_round::<i32>();
                let rect = caelum_ipc::Rect {
                    x: r.loc.x,
                    y: r.loc.y,
                    w: r.size.w,
                    h: r.size.h,
                };
                self.picker_end(Some(caelum_ipc::Event::AreaPicked { rect: Some(rect) }));
            }
            (Kind2::Color, LEFT, true) => {
                let color = self.pixel_at(pos);
                if let Err(e) = &color {
                    tracing::info!("color pick: {e}");
                }
                self.picker_end(Some(caelum_ipc::Event::ColorPicked { color: color.ok() }));
            }
            (Kind2::Window | Kind2::Point, LEFT, true) => self.picker_answer_at(Some(pos)),
            _ => {}
        }
        true
    }

    /// The sRGB colour shown at `pos` (without the pointer), windows hidden
    /// from captures included, as KWin's colour picker reads it.
    pub(crate) fn pixel_at(&mut self, pos: Point<f64, Logical>) -> Result<[f64; 3], String> {
        let output: Output = self.output_at(pos).ok_or("no output there")?;
        let geo = self
            .space
            .output_geometry(&output)
            .ok_or("output not mapped")?;
        let scale = output.current_scale().fractional_scale();
        let p: Point<i32, Physical> = (pos - geo.loc.to_f64()).to_physical(scale).to_i32_floor();
        let [r, g, b, _] = self.shown_pixel(&output, p)?;
        Ok([r, g, b].map(|v| f64::from(v) / 255.0))
    }
}
