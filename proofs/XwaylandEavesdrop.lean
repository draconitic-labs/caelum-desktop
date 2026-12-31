/-
  Caelum Xwayland eavesdropping (apps.md kink 7; `xwayland.rs`
  `wm_x11_eavesdrop`, `wm_x11_eavesdrop_focus`).

  Core Lean 4 only: `lean proofs/XwaylandEavesdrop.lean`.

  Keys a Wayland window gets are also sent to Xwayland, so X11 global
  hotkeys (X grabs) fire. Xwayland's keyboard state follows only the
  events it is sent, so a press it gets without the release leaves a key
  stuck down in every X11 window. KWin's `XwaylandInputFilter` keeps the
  set of keys it sent down (`m_pressedKeys`); Caelum keeps `eaves_keys`
  the same way:

  * a key already sent down is sent up whatever the filter says;
  * a release of a key never sent down is not sent;
  * a press of a key already down is not sent again;
  * nothing is sent while an X11 window has the keyboard;
  * when an X11 window takes the keyboard, every key still down is sent
    up first.

  `inv_step`: the keys Xwayland holds from these events are exactly
  `eaves_keys`, and `eaves_keys` is empty while an X11 window has the
  keyboard. `focus_x_releases_all`: so an X11 window that takes the
  keyboard finds no eavesdropped key stuck down.
-/

namespace Caelum.XwaylandEavesdrop

structure S where
  /-- `eaves_keys`: sent down to Xwayland, not yet up. -/
  sent : List Nat
  /-- The keys Xwayland holds from eavesdropped events. -/
  xheld : List Nat
  /-- An Xwayland surface has the keyboard. -/
  xfocus : Bool

inductive Ev where
  /-- A key the focused client got; `wanted`: the filter passes it. -/
  | key (k : Nat) (pressed wanted : Bool)
  /-- The keyboard moves to an Xwayland surface. -/
  | focusX
  /-- The keyboard moves to another client. -/
  | focusOther

/-- Releases sent for `keys`, as Xwayland applies them. -/
def releaseAll (held keys : List Nat) : List Nat :=
  keys.foldl (fun acc k => acc.erase k) held

/-- `wm_x11_eavesdrop` and `wm_x11_eavesdrop_focus`, in their order. -/
def step (s : S) : Ev → S
  | .key k pressed wanted =>
    if !s.sent.contains k && !wanted then s
    else if !pressed then
      if s.sent.contains k then
        if s.xfocus then { s with sent := s.sent.erase k }
        else { s with sent := s.sent.erase k, xheld := s.xheld.erase k }
      else s
    else if s.xfocus then s
    else if s.sent.contains k then s
    else { s with sent := k :: s.sent, xheld := k :: s.xheld }
  | .focusX => { sent := [], xheld := releaseAll s.xheld s.sent, xfocus := true }
  | .focusOther => { s with xfocus := false }

def Inv (s : S) : Prop := s.xheld = s.sent ∧ (s.xfocus = true → s.sent = [])

theorem releaseAll_self (l : List Nat) : releaseAll l l = [] := by
  induction l with
  | nil => rfl
  | cons a l ih =>
    unfold releaseAll at *
    simp only [List.foldl_cons, List.erase_cons_head]
    exact ih

theorem inv_step (s : S) (e : Ev) (h : Inv s) : Inv (step s e) := by
  obtain ⟨hx, hf⟩ := h
  cases e with
  | key k pressed wanted =>
    dsimp only [Inv, step]
    split
    · exact ⟨hx, hf⟩
    · split
      · split
        · split
          · rename_i hc hfx
            simp [hf hfx] at hc
          · rename_i hfx
            exact ⟨by simp [hx], fun h => absurd h hfx⟩
        · exact ⟨hx, hf⟩
      · split
        · exact ⟨hx, hf⟩
        · split
          · exact ⟨hx, hf⟩
          · rename_i hfx _
            exact ⟨by simp [hx], fun h => absurd h hfx⟩
  | focusX =>
    refine ⟨?_, fun _ => rfl⟩
    show releaseAll s.xheld s.sent = []
    rw [hx]
    exact releaseAll_self s.sent
  | focusOther => exact ⟨hx, fun h => absurd h Bool.false_ne_true⟩

def run (s : S) : List Ev → S
  | [] => s
  | e :: es => run (step s e) es

theorem inv_run (s : S) (es : List Ev) (h : Inv s) : Inv (run s es) := by
  induction es generalizing s with
  | nil => exact h
  | cons e es ih => exact ih _ (inv_step s e h)

def init : S := { sent := [], xheld := [], xfocus := false }

/-- From any history, an X11 window that takes the keyboard finds no
eavesdropped key held. -/
theorem focus_x_releases_all (es : List Ev) :
    (step (run init es) .focusX).xheld = [] := by
  have h := inv_run init es ⟨rfl, fun h => by simp [init] at h⟩
  show releaseAll (run init es).xheld (run init es).sent = []
  rw [h.1]
  exact releaseAll_self _

/-- A press is sent only for a key not already down: Xwayland never gets
two presses of one key without the release between. -/
theorem no_double_press (s : S) (k : Nat) (w : Bool) (h : s.sent.contains k = true) :
    step s (.key k true w) = s := by
  have h' : k ∈ s.sent := by simpa using h
  simp [step, h']

end Caelum.XwaylandEavesdrop
