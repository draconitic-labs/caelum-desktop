/-
  Caelum gap "No gamma control": design proofs.

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/Gamma.lean

  The program keeps, per output, the table clients want (`desired`), what
  it knows the kernel's GAMMA_LUT holds (`known`, `none` = unknown) and a
  `dirty` flag (`backend/gamma.rs`, `GammaState`). A client's table only
  sets `desired` and `dirty` (no commit); the commit happens at the start
  of the output's next frame, when no page flip of ours is pending.

  G1  the kernel's table equals the desired one after every frame while we
      hold the display, across another DRM master's writes while we were
      switched away, newly lit outputs, and resent tables (the invariant
      `Inv`, kept by every event);
  G2  committing at frame starts only when the desired table differs from
      the kernel's is the fewest commits any frame-boundary schedule can
      make while showing the desired table after every frame;
  G3  on a driver that latches at most one commit per vblank, separate
      gamma commits take vblanks from frames: content + gamma ≤ vblanks.
      This is the premise that fails for NVIDIA's CRTC-only commits, and the reason merging into the frame's commit would
      be the only zero-cost design on every driver.
-/

namespace Gamma

/-! ## G1. The kernel's LUT follows the desired one -/

/-- What one output's gamma looks like to the program and to the kernel.
    `α` is a gamma table (`Option<table>` in the code: `none` = bypass). -/
structure St (α : Type) where
  desired : α
  kernel : α
  known : Option α
  dirty : Bool
  /-- The session is active: we hold DRM master and our commits land. -/
  active : Bool

variable {α : Type} [DecidableEq α]

/-- The invariant `GammaState` keeps: while we hold the display, what we
    know of the kernel is true, and the kernel shows the desired table
    unless a commit is due. -/
def Inv (s : St α) : Prop :=
  s.active = true →
    (∀ k, s.known = some k → k = s.kernel) ∧ (s.kernel = s.desired ∨ s.dirty = true)

/-- `GammaState::set`: a client's table. An unchanged table changes
    nothing (no redraw, no commit). -/
def set (v : α) (s : St α) : St α :=
  if v = s.desired then s else { s with desired := v, dirty := true }

/-- `GammaState::forget`: the kernel's table is unknown (an output was just
    lit and may carry another compositor's LUT). -/
def forget (s : St α) : St α := { s with known := none, dirty := true }

/-- The session pauses (VT switch): another master may take the display. -/
def pause (s : St α) : St α := { s with active := false }

/-- The session resumes: `activate` in `udev.rs` forgets every output. -/
def resume (s : St α) : St α := forget { s with active := true }

/-- Another DRM master writes the LUT (only possible while we are paused). -/
def foreign (v : α) (s : St α) : St α := { s with kernel := v }

/-- A frame start (`GammaState::due` and a successful commit): if a commit
    is due and the kernel is not known to hold the desired table, commit it. -/
def frame (s : St α) : St α :=
  if s.active = true ∧ s.dirty = true then
    if s.known = some s.desired then { s with dirty := false }
    else { s with dirty := false, kernel := s.desired, known := some s.desired }
  else s

/-- A frame whose commit failed: the kernel keeps its table; the program
    asks for the bypass table `b` once more, or gives up if `b` itself
    failed (`GammaState::failed`; the client is told with `failed`). -/
def frameFail (b : α) (s : St α) : St α :=
  if s.desired = b then { s with dirty := false } else { s with desired := b, dirty := true }

theorem inv_set (v : α) (s : St α) (h : Inv s) : Inv (set v s) := by
  unfold set
  by_cases hv : v = s.desired
  · simp [hv]; exact h
  · simp only [hv, ite_false]
    intro ha
    exact ⟨(h ha).1, Or.inr rfl⟩

omit [DecidableEq α] in
theorem inv_forget (s : St α) : Inv (forget s) := by
  intro _
  refine ⟨?_, Or.inr rfl⟩
  intro k hk
  simp [forget] at hk

omit [DecidableEq α] in
theorem inv_pause (s : St α) : Inv (pause s) := by
  intro ha
  simp [pause] at ha

omit [DecidableEq α] in
theorem inv_resume (s : St α) : Inv (resume s) := inv_forget _

omit [DecidableEq α] in
theorem inv_foreign (v : α) (s : St α) (hp : s.active = false) : Inv (foreign v s) := by
  intro ha
  simp [foreign, hp] at ha

theorem inv_frame (s : St α) (h : Inv s) : Inv (frame s) := by
  unfold frame
  by_cases hc : s.active = true ∧ s.dirty = true
  · rw [ite_eq_left hc]
    have hk := (h hc.1).1
    by_cases hd : s.known = some s.desired
    · rw [ite_eq_left hd]
      intro _
      refine ⟨hk, Or.inl ?_⟩
      exact (hk s.desired hd).symm
    · rw [ite_eq_right hd]
      intro _
      refine ⟨?_, Or.inl rfl⟩
      intro k hk'
      simp at hk'
      exact hk'.symm
  · rw [ite_eq_right hc]; exact h

/-- A failed commit keeps the invariant as long as the table that failed
    was not the bypass table itself; that one case is the give-up, which
    is logged and reported to the client. -/
theorem inv_frameFail (b : α) (s : St α) (h : Inv s) (hd : s.desired ≠ b) :
    Inv (frameFail b s) := by
  unfold frameFail
  rw [ite_eq_right hd]
  intro ha
  exact ⟨(h ha).1, Or.inr rfl⟩

/-- The point of G1: after a frame while we hold the display, the kernel
    shows exactly the desired table, whatever happened before. -/
theorem frame_shows_desired (s : St α) (h : Inv s) (ha : s.active = true) :
    (frame s).kernel = (frame s).desired := by
  unfold frame
  by_cases hd : s.dirty = true
  · have hc : s.active = true ∧ s.dirty = true := ⟨ha, hd⟩
    rw [ite_eq_left hc]
    by_cases hk : s.known = some s.desired
    · rw [ite_eq_left hk]
      exact ((h ha).1 s.desired hk).symm
    · rw [ite_eq_right hk]
  · have hc : ¬ (s.active = true ∧ s.dirty = true) := fun hc => hd hc.2
    rw [ite_eq_right hc]
    rcases (h ha).2 with he | hd'
    · exact he
    · exact absurd hd' hd

omit [DecidableEq α] in
/-- A newly lit output starts from an arbitrary kernel table (whatever the
    previous compositor left, e.g. a night-light LUT) and still satisfies
    the invariant once forgotten, so its first frame resets it. -/
theorem lit_output_reset (d k : α) (kn : Option α) (dirty active : Bool) :
    Inv (forget ⟨d, k, kn, dirty, active⟩) := inv_forget _

/-! ## G2. Fewest commits -/

/-- The kernel's table after each frame of a commit schedule: frame `i`
    commits the desired table `ds[i]` when `cs[i]`. -/
def run : α → List α → List Bool → List α
  | _, [], _ => []
  | _, _ :: _, [] => []
  | k, d :: ds, c :: cs =>
    let k' := if c = true then d else k
    k' :: run k' ds cs

/-- Frames at which the desired table differs from the one before. -/
def changes : α → List α → Nat
  | _, [] => 0
  | p, d :: ds => (if d = p then 0 else 1) + changes d ds

def trues : List Bool → Nat
  | [] => 0
  | c :: cs => (if c = true then 1 else 0) + trues cs

/-- The program's schedule: commit exactly when the desired table differs
    from the kernel's (the kernel holds the previous desired table, G1). -/
def ours : α → List α → List Bool
  | _, [] => []
  | p, d :: ds => decide (d ≠ p) :: ours d ds

theorem ours_shows_desired (k : α) (ds : List α) : run k ds (ours k ds) = ds := by
  induction ds generalizing k with
  | nil => rfl
  | cons d ds ih =>
    simp only [ours, run]
    by_cases hd : d = k
    · subst hd; simp [ih]
    · simp [hd, ih]

theorem ours_count (k : α) (ds : List α) : trues (ours k ds) = changes k ds := by
  induction ds generalizing k with
  | nil => rfl
  | cons d ds ih =>
    simp only [ours, trues, changes, ih]
    by_cases hd : d = k <;> simp [hd]

/-- Lower bound: any frame-boundary schedule that shows the desired table
    after every frame commits at least `changes` times. -/
theorem fewest_commits (k : α) (ds : List α) (cs : List Bool)
    (hl : ds.length = cs.length) (hv : run k ds cs = ds) :
    changes k ds ≤ trues cs := by
  induction ds generalizing k cs with
  | nil => simp [changes]
  | cons d ds ih =>
    cases cs with
    | nil => simp at hl
    | cons c cs =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at hl
      simp only [run, List.cons.injEq] at hv
      have hk' : (if c = true then d else k) = d := hv.1
      rw [hk'] at hv
      have rest := ih d cs hl hv.2
      simp only [changes, trues]
      by_cases hd : d = k
      · simp only [hd, ite_true]
        rw [hd] at rest
        omega
      · have hc : c = true := by
          by_cases hc : c = true
          · exact hc
          · simp [hc] at hk'; exact absurd hk'.symm hd
        simp only [hd, hc, ite_true, ite_false]
        omega

/-! ## G3. Separate commits take vblanks -/

/-- What a CRTC latched at one vblank. -/
inductive Slot where
  | idle
  | content
  | gamma
  deriving DecidableEq

def countOf (s : Slot) : List Slot → Nat
  | [] => 0
  | x :: xs => (if x = s then 1 else 0) + countOf s xs

/-- With at most one commit per vblank, frames and separate gamma commits
    share the vblanks: content + gamma ≤ vblanks. -/
theorem slots_shared (xs : List Slot) :
    countOf .content xs + countOf .gamma xs ≤ xs.length := by
  induction xs with
  | nil => simp [countOf]
  | cons x xs ih =>
    simp only [countOf, List.length_cons]
    cases x <;> simp <;> omega

end Gamma

#print axioms Gamma.inv_frame
#print axioms Gamma.frame_shows_desired
#print axioms Gamma.fewest_commits
#print axioms Gamma.ours_shows_desired
#print axioms Gamma.slots_shared
