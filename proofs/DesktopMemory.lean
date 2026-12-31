/-!
# What a window and an activity remember per virtual desktop

Lean 4.37.1, core only
(no Mathlib). Check with `lean proofs/DesktopMemory.lean`
(exit 0, no `sorry`; `#print axioms` at the end).

**M (tiles).** KWin 6.8.4 keeps, for every desktop, which tile holds a
window (`TileManager::tileForWindow(window, desktop)`; a tile is an output's
quick or custom tile, so its output is part of it). A desktop switch
requests, for each window on the new desktop, its tile there or none
(`Workspace::updateWindowVisibilityAndActivateOnDesktopChange` →
`Window::requestTile`); tiling on the current desktop replaces the window's
tile there (`Tile::manage` evacuates the desktop's root tiles of every
output); leaving it there drops it (`Tile::unmanage`); a maximize forgets
all (`exitQuickTileMode` → `forgetWindow(this, nullptr)` on every output).

Caelum (`caelum-comp/src/wm/tile_tree.rs`) keeps the live layout
(`WmData::layout`) for the desktop the window shows (`live`) and a map
`held` for the others. `Mem.move` is `wm_tiles_sync`. Results:

* `move_kwin`: a desktop change leaves KWin's membership unchanged;
* `move_cur`: the layout taken is KWin's requested tile, `kwin r`;
* `set_kwin`, `forget_kwin`: tiling and untiling on the shown desktop,
  and a maximize, are KWin's `manage`/`unmanage` and `exitQuickTileMode`;
* `ext_kwin`: under `Inv` (no entry for the shown desktop) a state is
  determined by its desktop and KWin's membership, so the two-part
  representation loses and duplicates nothing;
* `move_back`: away and back is the identity, for any number of desktops.

**L (activities).** KWin records `m_lastVirtualDesktop[current]` on every
desktop change (`Activities::notifyCurrentDesktopChanged`) and, when the
activity changes, makes the new activity's record current
(`Activities::slotCurrentChanged`). Caelum (`wm/activities.rs`) records the
desktop only when it leaves an activity; `Act.view` adds the live desktop
to its map, which is what it writes to disk. Results:

* `cDesk_view`, `cSwitch_view_recorded`: with a record for the activity
  entered, Caelum's view moves exactly as KWin's state;
* `cSwitch_visible`: every switch lands on KWin's activity and desktop;
* `cSwitch_view_unrecorded`, `kwin_forgets`, `caelum_returns`: the one
  difference. KWin has no record for an activity entered without one
  until the desktop changes there, so it does not return to it; Caelum
  records the desktop on leaving, so it does (`return_to`);
* `activation_kwin`, `activation_caelum`: activating a window on another
  activity ends on the same activity and desktop, but KWin switches the
  desktop first, inside the old activity, which then remembers the
  window's desktop; Caelum switches the activity first and the old
  activity keeps its own.
-/

namespace DesktopMemory

/-- `f` with `k` mapped to `v`. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (k : α) (v : β) : α → β :=
  fun x => if x = k then v else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (k : α) (v : β) :
    upd f k v k = v := by simp [upd]

theorem upd_upd_same {α β : Type} [DecidableEq α] (f : α → β) (k : α) (v w : β) :
    upd (upd f k v) k w = upd f k w := by
  funext x; by_cases hx : x = k <;> simp [upd, hx]

/-! ## M. Tile membership per desktop -/

/-- A window's tiles: the live one on the desktop it shows, and the rest. -/
structure Mem (T : Type) where
  live : Nat
  cur : Option T
  held : Nat → Option T

variable {T : Type}

/-- No entry for the shown desktop: that one is `cur`. -/
def Mem.Inv (s : Mem T) : Prop := s.held s.live = none

/-- KWin's membership: the tile on every desktop. -/
def Mem.kwin (s : Mem T) : Nat → Option T := upd s.held s.live s.cur

/-- `wm_tiles_sync`: the window now shows desktop `r`. -/
def Mem.move (s : Mem T) (r : Nat) : Mem T :=
  if r = s.live then s
  else { live := r, cur := s.held r, held := upd (upd s.held s.live s.cur) r none }

/-- Tiled (`some`) or untiled (`none`) on the shown desktop. -/
def Mem.set (s : Mem T) (t : Option T) : Mem T := { s with cur := t }

/-- A maximize: KWin's `exitQuickTileMode`. -/
def Mem.forget (s : Mem T) : Mem T := { s with cur := none, held := fun _ => none }

theorem move_live (s : Mem T) (r : Nat) : (s.move r).live = r := by
  unfold Mem.move
  split
  · next h => exact h.symm
  · rfl

theorem move_inv (s : Mem T) (r : Nat) (h : s.Inv) : (s.move r).Inv := by
  unfold Mem.move Mem.Inv
  split
  · exact h
  · simp

theorem move_kwin (s : Mem T) (r : Nat) : (s.move r).kwin = s.kwin := by
  unfold Mem.move
  split
  · rfl
  · next hr =>
    funext x
    unfold Mem.kwin
    by_cases hx : x = r
    · subst hx; simp [upd, hr]
    · simp [upd, hx]

theorem move_cur (s : Mem T) (r : Nat) : (s.move r).cur = s.kwin r := by
  unfold Mem.move Mem.kwin
  split
  · next hr => subst hr; simp
  · next hr => simp [upd, hr]

theorem set_kwin (s : Mem T) (t : Option T) : (s.set t).kwin = upd s.kwin s.live t := by
  funext x
  unfold Mem.set Mem.kwin
  by_cases hx : x = s.live <;> simp [upd, hx]

theorem set_inv (s : Mem T) (t : Option T) (h : s.Inv) : (s.set t).Inv := h

theorem forget_kwin (s : Mem T) : s.forget.kwin = fun _ => none := by
  funext x
  by_cases hx : x = s.live <;> simp [Mem.forget, Mem.kwin, upd, hx]

theorem forget_inv (s : Mem T) : s.forget.Inv := rfl

theorem ext_kwin (s t : Mem T) (hs : s.Inv) (ht : t.Inv) (hl : s.live = t.live)
    (hk : s.kwin = t.kwin) : s = t := by
  have hc : s.cur = t.cur := by
    have e := congrFun hk s.live
    simp [Mem.kwin, upd, hl] at e
    exact e
  have hh : s.held = t.held := by
    funext x
    by_cases hx : x = s.live
    · unfold Mem.Inv at hs ht
      rw [hx, hs, hl, ht]
    · have e := congrFun hk x
      have hx' : x ≠ t.live := hl ▸ hx
      simp [Mem.kwin, upd, hx, hx'] at e
      exact e
  cases s
  cases t
  simp only [Mem.mk.injEq]
  exact ⟨hl, hc, hh⟩

/-- Away to any desktop and back: nothing changed. -/
theorem move_back (s : Mem T) (r : Nat) (h : s.Inv) : (s.move r).move s.live = s := by
  apply ext_kwin
  · exact move_inv _ _ (move_inv _ _ h)
  · exact h
  · exact move_live _ _
  · rw [move_kwin, move_kwin]

/-! ## L. The last desktop of each activity -/

structure Act (A : Type) where
  cur : A
  desk : Nat
  last : A → Option Nat

variable {A : Type} [DecidableEq A]

/-- KWin: a desktop change, recorded for the current activity. -/
def Act.kDesk (s : Act A) (e : Nat) : Act A :=
  { s with desk := e, last := upd s.last s.cur (some e) }

/-- KWin: `slotCurrentChanged`. -/
def Act.kSwitch (s : Act A) (b : A) : Act A :=
  if b = s.cur then s
  else match s.last b with
    | some e => ({ s with cur := b } : Act A).kDesk e
    | none => { s with cur := b }

/-- Caelum: a desktop change. -/
def Act.cDesk (s : Act A) (e : Nat) : Act A := { s with desk := e }

/-- Caelum: `wm_activities_entered`. -/
def Act.cSwitch (s : Act A) (b : A) : Act A :=
  if b = s.cur then s
  else { cur := b, desk := (s.last b).getD s.desk, last := upd s.last s.cur (some s.desk) }

/-- Caelum's map with the live desktop for the current activity (what it
writes to disk). -/
def Act.view (s : Act A) : Act A := { s with last := upd s.last s.cur (some s.desk) }

theorem cDesk_view (s : Act A) (e : Nat) : (s.cDesk e).view = s.view.kDesk e := by
  simp only [Act.cDesk, Act.view, Act.kDesk, upd_upd_same]

theorem cSwitch_view_recorded (s : Act A) (b : A) (e : Nat) (hb : s.last b = some e) :
    (s.cSwitch b).view = s.view.kSwitch b := by
  by_cases h : b = s.cur
  · simp [Act.cSwitch, Act.kSwitch, Act.view, h]
  · have hv : upd s.last s.cur (some s.desk) b = some e := by simp [upd, h, hb]
    simp [Act.cSwitch, Act.kSwitch, Act.view, Act.kDesk, h, hv, hb]

theorem cSwitch_visible (s : Act A) (b : A) :
    (s.cSwitch b).cur = (s.view.kSwitch b).cur ∧ (s.cSwitch b).desk = (s.view.kSwitch b).desk := by
  by_cases h : b = s.cur
  · simp [Act.cSwitch, Act.kSwitch, Act.view, h]
  · have hv : upd s.last s.cur (some s.desk) b = s.last b := by simp [upd, h]
    cases hb : s.last b <;> simp [Act.cSwitch, Act.kSwitch, Act.view, Act.kDesk, h, hv, hb]

theorem cSwitch_view_unrecorded (s : Act A) (b : A) (hb : s.last b = none) (h : b ≠ s.cur) :
    (s.view.kSwitch b).last b = none ∧ (s.cSwitch b).view.last b = some s.desk := by
  have hv : upd s.last s.cur (some s.desk) b = none := by simp [upd, h, hb]
  constructor
  · simp [Act.kSwitch, Act.view, h, hv]
  · simp [Act.cSwitch, Act.view, h, hb]

/-- Switching to `a` lands on the record of `a` in the view: the desktop in
use when `a` was last left or its desktop last changed. -/
theorem return_to (s : Act A) (a : A) (h : a ≠ s.cur) :
    (s.cSwitch a).desk = (s.view.last a).getD s.desk := by
  simp [Act.cSwitch, Act.view, upd, h]

/-- KWin: enter activity 1 (no record), change to desktop 1 there, go back:
activity 0 had no record, so the desktop stays 1. -/
theorem kwin_forgets :
    let t : Act Nat := { cur := 0, desk := 0, last := fun _ => none }
    ((t.kSwitch 1).kDesk 1).kSwitch 0 |>.desk = 1 := by
  rfl

/-- Caelum, the same steps: back on desktop 0, where activity 0 was left. -/
theorem caelum_returns :
    let t : Act Nat := { cur := 0, desk := 0, last := fun _ => none }
    ((t.cSwitch 1).cDesk 1).cSwitch 0 |>.desk = 0 := by
  rfl

/-- KWin's `activateWindow` for a window on desktop `w` of activity `b`:
the desktop changes first (recorded for the old activity), then
`setCurrent(b, w)` records `w` for `b` and switches. -/
theorem activation_kwin (s : Act A) (b : A) (w : Nat) (h : b ≠ s.cur) :
    let t := s.view.kDesk w
    let k := ({ t with last := upd t.last b (some w) } : Act A).kSwitch b
    k.cur = b ∧ k.desk = w ∧ k.last s.cur = some w := by
  have hc : s.cur ≠ b := fun e => h e.symm
  simp [Act.view, Act.kDesk, Act.kSwitch, upd, h, hc]

/-- Caelum: the record for `b` is set and the activity switches first;
the desktop is then already `w`, and the old activity keeps its own. -/
theorem activation_caelum (s : Act A) (b : A) (w : Nat) (h : b ≠ s.cur) :
    let c := ({ s with last := upd s.last b (some w) } : Act A).cSwitch b
    c.cur = b ∧ c.desk = w ∧ c.view.last s.cur = some s.desk := by
  have hc : s.cur ≠ b := fun e => h e.symm
  simp [Act.cSwitch, Act.view, upd, h, hc]

end DesktopMemory

#print axioms DesktopMemory.move_back
#print axioms DesktopMemory.move_cur
#print axioms DesktopMemory.set_kwin
#print axioms DesktopMemory.forget_kwin
#print axioms DesktopMemory.ext_kwin
#print axioms DesktopMemory.cDesk_view
#print axioms DesktopMemory.cSwitch_view_recorded
#print axioms DesktopMemory.cSwitch_visible
#print axioms DesktopMemory.cSwitch_view_unrecorded
#print axioms DesktopMemory.return_to
#print axioms DesktopMemory.kwin_forgets
#print axioms DesktopMemory.caelum_returns
#print axioms DesktopMemory.activation_kwin
#print axioms DesktopMemory.activation_caelum
