/-!
# The window-manager details still different from KWin 6.8

Lean 4.36.0, core only (no
Mathlib). Check with `lean proofs/WmDetails.lean`
(exit 0, no `sorry`).

Each block names the program expression it justifies and the decision it
supports. KWin references are to KWin 6.8.4 (`src/xdgshellwindow.cpp`,
`src/plugins/zoom/zoom.cpp`, `src/layers.cpp`).
-/

namespace WmDetails

/-! ## M. Partial maximize: two independent axes and one restore rectangle

KWin (`XdgToplevelWindow::maximize`, not quick-tiled): the restore
geometry keeps the axes that were maximized and takes the current geometry
on the others; the new geometry is the maximize area on maximized axes, the
restore (grown to the minimum size about its centre) on axes that stop
being maximized, and the current geometry on the rest.

Program: `wm/states.rs` `wm_maximize`, one axis at a time with
`axis_step`. Decision: the mode is two bits (`Layout::Maximized`,
`MaxVertical`, `MaxHorizontal`) over the existing single `restore`
rectangle; no stack of restores is needed. -/

/-- An interval on one axis: start and length (logical px). -/
structure Iv where
  lo : Int
  len : Int
  deriving DecidableEq, Repr

/-- Leaving a maximized axis: the restore interval, grown to the minimum
`m` about its centre (KWin `setWidth(max(restore.width, min))` then
`moveHorizontalCenter`), in the program's integer form. -/
def centred (r : Iv) (m : Int) : Iv :=
  if m ≤ r.len then r else ⟨r.lo - (m - r.len) / 2, m⟩

/-- One axis of KWin's `maximize`: `(geometry, restore)` after a mode
change from `wasMax` to `isMax` on this axis. -/
def axisStep (wasMax isMax : Bool) (area restore cur : Iv) (m : Int) : Iv × Iv :=
  let r := if wasMax then restore else cur
  (if isMax then area else if wasMax then centred r m else cur, r)

/-- Maximizing an axis and leaving it again returns the window to where it
was, when it is at least the minimum size. -/
theorem round_trip (area r0 cur : Iv) (m : Int) (hm : m ≤ cur.len) :
    let s1 := axisStep false true area r0 cur m
    (axisStep true false area s1.2 s1.1 m).1 = cur := by
  simp [axisStep, centred, hm]

/-- Boundary: a window below the minimum comes back larger (the client's
minimum wins, as in KWin). Smallest case. -/
theorem round_trip_grows :
    let s1 := axisStep false true ⟨0, 100⟩ ⟨0, 0⟩ ⟨10, 20⟩ 40
    (axisStep true false ⟨0, 100⟩ s1.2 s1.1 40).1 = ⟨0, 40⟩ := by
  decide

/-- An axis that is maximized neither before nor after keeps the current
geometry: moving a vertically maximized window sideways survives any later
change of the vertical axis. -/
theorem free_axis_kept (area r cur : Iv) (m : Int) :
    axisStep false false area r cur m = (cur, cur) := by
  simp [axisStep]

/-- Both axes: the window's frame and restore. -/
structure Frame where
  x : Iv
  y : Iv
  rx : Iv
  ry : Iv

/-- KWin's `maximize(new)` from mode `(h, v)` to `(h', v')`. -/
def step (h v h' v' : Bool) (ax ay : Iv) (mx my : Int) (f : Frame) : Frame :=
  let sx := axisStep h h' ax f.rx f.x mx
  let sy := axisStep v v' ay f.ry f.y my
  ⟨sx.1, sy.1, sx.2, sy.2⟩

/-- Toggling horizontal then vertical gives the same frame and restore as
vertical then horizontal: the order of the middle- and right-button clicks
does not matter. -/
theorem toggle_order_irrelevant (ax ay : Iv) (mx my : Int) (f : Frame) :
    step true false true true ax ay mx my (step false false true false ax ay mx my f)
      = step false true true true ax ay mx my (step false false false true ax ay mx my f) := by
  simp [step, axisStep]

/-- Free → vertical → full (KWin's `MaximizeOp` from a partial mode) →
restore (`MaximizeOp` again) is the original frame. -/
theorem free_vertical_full_free (ax ay : Iv) (mx my : Int) (f : Frame)
    (hx : mx ≤ f.x.len) (hy : my ≤ f.y.len) :
    let f1 := step false false false true ax ay mx my f
    let f2 := step false true true true ax ay mx my f1
    let f3 := step true true false false ax ay mx my f2
    f3.x = f.x ∧ f3.y = f.y := by
  simp [step, axisStep, centred, hx, hy]

/-! ## P. Panels raised one by one: a one-pass merge per frame

KWin keeps every dock in the unconstrained stacking order; a panel (layer
shell `Top`, `AboveLayer`) is above a window exactly when the window is in
a lower layer, or in `AboveLayer` and raised before the panel. Program
(`wm/stacking.rs`): each window caches a key at restack (0 below the above
layer, its raise stamp in it, `u64::MAX` above it); each panel has its own
raise stamp. Keys are non-increasing top-first (window-rules S2), stamps
are distinct from keys (one clock; 0 and MAX are never stamps). Per frame
and per hit test the windows (top-first) and the panels (stamp descending)
are merged in one pass: before a window go the remaining panels whose
stamp exceeds its key.

Decision: no sort per frame; one pass, O(windows + panels). -/

/-- A drawn item: a window's key or a panel's stamp. -/
inductive Item where
  | win (k : Nat)
  | panel (s : Nat)
  deriving DecidableEq, Repr

/-- The program's merge, top first. -/
def merge : List Nat → List Nat → List Item
  | [], ps => ps.map Item.panel
  | k :: ws, ps =>
    (ps.takeWhile (fun s => decide (s > k))).map Item.panel
      ++ Item.win k :: merge ws (ps.dropWhile (fun s => decide (s > k)))

/-- KWin's order between a panel and a window (top first): the panel goes
first exactly when its stamp is newer than the window's key. -/
def Above : Item → Item → Prop
  | .panel s, .win k => s > k
  | .win k, .panel s => ¬ s > k
  | _, _ => True

theorem mem_takeWhile {p : Nat → Bool} {s : Nat} :
    ∀ {l : List Nat}, s ∈ l.takeWhile p → p s = true
  | [], h => by simp at h
  | x :: xs, h => by
    by_cases hx : p x = true
    · simp only [List.takeWhile, hx] at h
      rcases List.mem_cons.mp h with h | h
      · subst h; exact hx
      · exact mem_takeWhile h
    · simp [List.takeWhile, hx] at h

theorem mem_dropWhile_gt {k s : Nat} :
    ∀ {l : List Nat}, l.Pairwise (· > ·) →
      s ∈ l.dropWhile (fun x => decide (x > k)) → ¬ s > k
  | [], _, h => by simp at h
  | x :: xs, hp, h => by
    rw [List.pairwise_cons] at hp
    by_cases hx : x > k
    · simp only [List.dropWhile, hx, decide_true] at h
      exact mem_dropWhile_gt hp.2 h
    · simp only [List.dropWhile, hx, decide_false] at h
      rcases List.mem_cons.mp h with h | h
      · subst h; exact hx
      · have := hp.1 s h; omega

theorem mem_dropWhile {p : Nat → Bool} {s : Nat} :
    ∀ {l : List Nat}, s ∈ l.dropWhile p → s ∈ l
  | [], h => h
  | x :: xs, h => by
    by_cases hx : p x = true
    · simp only [List.dropWhile, hx] at h
      exact List.mem_cons_of_mem x (mem_dropWhile h)
    · simp only [List.dropWhile, hx] at h
      exact h

/-- Every panel in the merge comes from the panel list, every window from
the window list. -/
theorem mem_merge_panel {s : Nat} :
    ∀ {ws ps : List Nat}, Item.panel s ∈ merge ws ps → s ∈ ps
  | [], ps, h => by simpa [merge] using h
  | k :: ws, ps, h => by
    simp only [merge, List.mem_append, List.mem_map, List.mem_cons] at h
    rcases h with ⟨t, ht, he⟩ | h | h
    · cases he
      rw [← List.takeWhile_append_dropWhile (p := fun s => decide (s > k)) (l := ps)]
      exact List.mem_append_left _ ht
    · cases h
    · exact mem_dropWhile (mem_merge_panel h)

theorem mem_merge_win {k : Nat} :
    ∀ {ws ps : List Nat}, Item.win k ∈ merge ws ps → k ∈ ws
  | [], ps, h => by simp [merge] at h
  | j :: ws, ps, h => by
    simp only [merge, List.mem_append, List.mem_map, List.mem_cons] at h
    rcases h with ⟨t, _, he⟩ | h | h
    · cases he
    · cases h; exact List.mem_cons_self
    · exact List.mem_cons_of_mem j (mem_merge_win h)

/-- The merge is KWin's order: every panel drawn before a window has a newer
stamp than the window's key, and every panel drawn after it does not. -/
theorem merge_is_kwin_order :
    ∀ (ws ps : List Nat), ws.Pairwise (· ≥ ·) → ps.Pairwise (· > ·) →
      (merge ws ps).Pairwise Above
  | [], ps, _, _ => by
    simp only [merge]
    rw [List.pairwise_map]
    exact List.Pairwise.imp (fun _ => trivial) (List.pairwise_of_forall (R := fun _ _ => True) (fun _ _ => trivial))
  | k :: ws, ps, hw, hp => by
    rw [List.pairwise_cons] at hw
    have hrest : (ps.dropWhile (fun s => decide (s > k))).Pairwise (· > ·) :=
      hp.sublist (List.dropWhile_sublist _)
    have ih := merge_is_kwin_order ws _ hw.2 hrest
    simp only [merge]
    rw [List.pairwise_append]
    refine ⟨?_, ?_, ?_⟩
    · rw [List.pairwise_map]
      exact List.pairwise_of_forall (fun _ _ => trivial)
    · rw [List.pairwise_cons]
      refine ⟨?_, ih⟩
      intro b hb
      cases b with
      | win k' => trivial
      | panel s => exact mem_dropWhile_gt hp (mem_merge_panel hb)
    · intro a ha b hb
      rw [List.mem_map] at ha
      obtain ⟨s, hs, rfl⟩ := ha
      have hsk : s > k := by simpa using mem_takeWhile hs
      rcases List.mem_cons.mp hb with rfl | hb
      · exact hsk
      · cases b with
        | panel _ => trivial
        | win k' =>
          have := hw.1 k' (mem_merge_win hb)
          show s > k'
          omega

/-- Nothing is lost or reordered: the windows keep the shown order and the
panels their stamp order. -/
def wins : List Item → List Nat
  | [] => []
  | .win k :: l => k :: wins l
  | .panel _ :: l => wins l

def panels : List Item → List Nat
  | [] => []
  | .win _ :: l => panels l
  | .panel s :: l => s :: panels l

theorem wins_append (a b : List Item) : wins (a ++ b) = wins a ++ wins b := by
  induction a with
  | nil => rfl
  | cons x xs ih => cases x <;> simp [wins, ih]

theorem panels_append (a b : List Item) : panels (a ++ b) = panels a ++ panels b := by
  induction a with
  | nil => rfl
  | cons x xs ih => cases x <;> simp [panels, ih]

theorem wins_map_panel (l : List Nat) : wins (l.map Item.panel) = [] := by
  induction l with
  | nil => rfl
  | cons x xs ih => simp [wins, ih]

theorem panels_map_panel (l : List Nat) : panels (l.map Item.panel) = l := by
  induction l with
  | nil => rfl
  | cons x xs ih => simp [panels, ih]

theorem merge_keeps_windows : ∀ (ws ps : List Nat), wins (merge ws ps) = ws
  | [], ps => by simp [merge, wins_map_panel]
  | k :: ws, ps => by
    simp [merge, wins_append, wins_map_panel, wins, merge_keeps_windows ws]

theorem merge_keeps_panels : ∀ (ws ps : List Nat), panels (merge ws ps) = ps
  | [], ps => by simp [merge, panels_map_panel]
  | k :: ws, ps => by
    simp only [merge, panels_append, panels_map_panel, panels, merge_keeps_panels ws]
    exact List.takeWhile_append_dropWhile

/-- The user's case and a two-panel case, decided: a kept-above companion
(key 7) raised after panel 5 but before panel 9; a normal window (key 0). -/
example : merge [7, 0] [9, 5] = [.panel 9, .win 7, .panel 5, .win 0] := by decide

/-! ## Z. Zoom on every output: one canvas, magnified about the pointer

KWin's zoom (`zoom.cpp`, proportional tracking, the default): the
translation is `-p·(z-1)`, so a canvas point `x` is shown at
`p + z·(x-p)` on every output, and each output draws every output's
picture under that one transform. Output `O` therefore shows the canvas
region `p + (O-p)/z`.

Program (`render.rs`, `wm/render.rs`): each output's elements are placed
relative to the output and rescaled about the pointer in the same local
coordinates (identity `local_zoom`), and taken from the region the output
shows, which reaches into neighbouring outputs exactly when the pointer is
on another output (`shown_inside_iff`). Decision: on an output without
the pointer, magnifying only its own elements is not KWin's picture; the
elements come from every output whose area meets the shown region. -/

/-- Scaling about the pointer in output-local coordinates is the global
zoom moved by the output's origin `o` (zoom factor `z`, any ring). -/
theorem local_zoom (p x o z : Int) :
    (p - o) + z * ((x - o) - (p - o)) = (p + z * (x - p)) - o := by
  have h : (x - o) - (p - o) = x - p := by omega
  rw [h]; omega

theorem mul_nonneg_iff {c d : Int} (hc : 0 < c) : 0 ≤ c * d ↔ 0 ≤ d := by
  constructor
  · intro h
    by_cases hd : 0 ≤ d
    · exact hd
    · have := Int.mul_neg_of_pos_of_neg hc (by omega : d < 0); omega
  · intro h; exact Int.mul_nonneg (by omega) h

/-- One axis of output `[lo, hi]`, zoom `a/b > 1`, pointer `p`; coordinates
multiplied by `a`. The region the output shows, `p + (O-p)·b/a`, lies
inside the output exactly when the pointer is on it. -/
theorem shown_inside_iff (a b lo hi p : Int) (hab : b < a) :
    (a * lo ≤ a * p + b * (lo - p) ∧ a * p + b * (hi - p) ≤ a * hi)
      ↔ (lo ≤ p ∧ p ≤ hi) := by
  have hc : 0 < a - b := by omega
  have e1 : a * p + b * (lo - p) - a * lo = (a - b) * (p - lo) := by
    simp only [Int.mul_sub, Int.sub_mul]; omega
  have e2 : a * hi - (a * p + b * (hi - p)) = (a - b) * (hi - p) := by
    simp only [Int.mul_sub, Int.sub_mul]; omega
  have k1 := mul_nonneg_iff (d := p - lo) hc
  have k2 := mul_nonneg_iff (d := hi - p) hc
  constructor
  · intro ⟨h1, h2⟩
    exact ⟨by have := k1.mp (by omega); omega, by have := k2.mp (by omega); omega⟩
  · intro ⟨h1, h2⟩
    exact ⟨by have := k1.mpr (by omega); omega, by have := k2.mpr (by omega); omega⟩

/-- The smallest revealing case: two 100 px outputs side by side, zoom 2,
pointer at 50 on the left one. The right output shows canvas 75..125: a
quarter of it is the left output's picture. -/
example : (2 * 50 + 1 * (100 - 50), 2 * 50 + 1 * (200 - 50)) = (150, 250) := by decide

/-! ## S. Hot corners: KWin's `Edge::check` on the trigger pixel

The pointer sits on the trigger pixel at every event (the 30 px reset
distance never applies) and the push-back is non-zero. `trig` is
`m_lastTrigger`, `reset` is `m_lastReset`; `D` the activation delay, `R`
the reactivation threshold (`wm/screen_edges.rs` `check`). -/

structure Edge where
  trig : Option Nat
  reset : Option Nat

/-- Still cooling down after the last activation. -/
def cooling (D R t : Nat) (e : Edge) : Bool :=
  match e.trig with
  | some l => decide (t - l < R - D)
  | none => false

/-- One motion event at time `t`: whether it acts, and the new state. -/
def edgeStep (D R t : Nat) (e : Edge) : Bool × Edge :=
  if cooling D R t e then (false, { e with trig := some t })
  else match e.reset with
    | some r =>
      if t - r ≤ R then
        (if D ≤ t - r then (true, ⟨some t, none⟩) else (false, e))
      else (false, { e with reset := some t })
    | none => (false, { e with reset := some t })

/-- Whether any of the events at `ts` acts. -/
def anyActs (D R : Nat) : List Nat → Edge → Bool
  | [], _ => false
  | t :: ts, e => (edgeStep D R t e).1 || anyActs D R ts (edgeStep D R t e).2

/-- A first push never acts: an attempt needs a second event. -/
theorem first_push_never_acts (D R t : Nat) : (edgeStep D R t ⟨none, none⟩).1 = false := by
  simp [edgeStep, cooling]

/-- An event acts only between `D` and `R` after the attempt began. -/
theorem acts_only_after_delay (D R t : Nat) (e : Edge) (h : (edgeStep D R t e).1 = true) :
    ∃ r, e.reset = some r ∧ D ≤ t - r ∧ t - r ≤ R := by
  unfold edgeStep at h
  split at h
  · simp at h
  · cases hr : e.reset with
    | none => simp [hr] at h
    | some r =>
      simp only [hr] at h
      by_cases h1 : t - r ≤ R
      · by_cases h2 : D ≤ t - r
        · exact ⟨r, rfl, h2, h1⟩
        · simp [h1, h2] at h
      · simp [h1] at h

/-- Consecutive gaps below `g`, starting after `l`. -/
def Chain (g : Nat) : Nat → List Nat → Prop
  | _, [] => True
  | l, t :: ts => t - l < g ∧ Chain g t ts

/-- Held in the corner: after an activation (or a cooling event) at `l`,
events spaced less than `R - D` apart never act again; the user must
pause for `R - D` (275 ms by default). -/
theorem held_never_reacts (D R : Nat) :
    ∀ (ts : List Nat) (l : Nat) (e : Edge), e.trig = some l →
      Chain (R - D) l ts → anyActs D R ts e = false := by
  intro ts
  induction ts with
  | nil => intro _ _ _ _; rfl
  | cons t ts ih =>
    intro l e h hc
    have hcool : cooling D R t e = true := by simp [cooling, h, hc.1]
    have hs : edgeStep D R t e = (false, { e with trig := some t }) := by
      simp [edgeStep, hcool]
    simp only [anyActs, hs, Bool.false_or]
    exact ih t { e with trig := some t } rfl hc.2

/-- KWin's defaults (75 ms, 350 ms): pushes 120 ms apart act, 30 ms apart
do not, nor do pushes 400 ms apart. -/
example : anyActs 75 350 [1000, 1120] ⟨none, none⟩ = true := by decide
example : anyActs 75 350 [1000, 1030] ⟨none, none⟩ = false := by decide
example : anyActs 75 350 [1000, 1400] ⟨none, none⟩ = false := by decide

end WmDetails
