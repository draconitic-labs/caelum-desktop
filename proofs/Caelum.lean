/-
  Caelum design proofs.

  Each theorem backs one design decision; the
  comment above it names the decision. Core Lean 4 only (no Mathlib), so
  `lean Caelum.lean` checks it with a plain toolchain.
-/

namespace Caelum

/-! ## D1. Damage accumulated over buffer age

A swapchain buffer last painted with frame `k` is reused for frame `k + a`
(its "age" is `a`). Frame `j + 1` differs from frame `j` only inside the
damage `D (j + 1)`. Decision: repaint exactly the union of the last `a`
damages; nothing outside it needs drawing. -/

/-- Union of the damage of frames `k+1 .. k+a`. -/
def ageUnion {P : Type} (D : Nat → P → Bool) (k : Nat) : Nat → P → Bool
  | 0, _ => false
  | a + 1, p => D (k + a + 1) p || ageUnion D k a p

theorem unchanged_outside_union {P C : Type} (F : Nat → P → C) (D : Nat → P → Bool)
    (hD : ∀ j p, D (j + 1) p = false → F (j + 1) p = F j p) (k : Nat) :
    ∀ a p, ageUnion D k a p = false → F (k + a) p = F k p := by
  intro a
  induction a with
  | zero => intro p _; rfl
  | succ a ih =>
    intro p h
    simp only [ageUnion, Bool.or_eq_false_iff] at h
    have step : F (k + a + 1) p = F (k + a) p := hD (k + a) p h.1
    calc F (k + (a + 1)) p = F (k + a + 1) p := rfl
      _ = F (k + a) p := step
      _ = F k p := ih p h.2

/-- Repainting the age union of a buffer that held frame `k` yields frame `k + a`. -/
theorem repaint_age_union {P C : Type} (F : Nat → P → C) (D : Nat → P → Bool)
    (hD : ∀ j p, D (j + 1) p = false → F (j + 1) p = F j p) (k a : Nat)
    (B : P → C) (hB : B = F k) :
    (fun p => if ageUnion D k a p then F (k + a) p else B p) = F (k + a) := by
  funext p
  cases h : ageUnion D k a p with
  | true => rfl
  | false =>
    simp only [Bool.false_eq_true, ite_false]
    rw [hB]
    exact (unchanged_outside_union F D hD k a p h).symm

/-- Boundary: repainting only the newest damage is wrong for age 2. Frame 1
damaged everything, frame 2 nothing; a buffer still holding frame 0 stays
stale. So the age union is needed, not just the last damage. -/
theorem newest_damage_alone_fails :
    let F : Nat → Bool → Nat := fun j _ => if j = 0 then 0 else 1
    let D : Nat → Bool → Bool := fun j _ => j == 1
    (fun p => if D 2 p then F 2 p else F 0 p) ≠ F 2 := by
  intro F D h
  have := congrFun h true
  simp [F, D] at this

/-! ## D2. Opaque culling, frame-callback withholding and direct scanout

Layers are composited top first. Decision: where a layer covers a pixel
opaquely, nothing beneath it is drawn, and a surface entirely beneath
opaque coverage gets no frame callbacks (its content cannot change the
output, so the client may stop rendering). If one opaque layer covers the
whole output, the output is that layer: scan it out directly. -/

structure Layer (P C : Type) where
  covers : P → Bool
  solid : P → Bool
  color : P → C

/-- Top-first composition over a background, with a blend for translucent pixels. -/
def compose {P C : Type} (blend : C → C → C) (bg : P → C) : List (Layer P C) → P → C
  | [], p => bg p
  | l :: ls, p =>
    if l.covers p then
      if l.solid p then l.color p else blend (l.color p) (compose blend bg ls p)
    else compose blend bg ls p

/-- Layers under an opaque cover are irrelevant at that pixel, whatever they are. -/
theorem below_opaque_irrelevant {P C : Type} (blend : C → C → C) (bg bg' : P → C)
    (pre ls ls' : List (Layer P C)) (p : P)
    (h : ∃ l ∈ pre, l.covers p = true ∧ l.solid p = true) :
    compose blend bg (pre ++ ls) p = compose blend bg' (pre ++ ls') p := by
  induction pre with
  | nil => simp at h
  | cons l rest ih =>
    simp only [List.cons_append, compose]
    by_cases hc : l.covers p = true
    · by_cases ho : l.solid p = true
      · simp [hc, ho]
      · have h' : ∃ m ∈ rest, m.covers p = true ∧ m.solid p = true := by
          obtain ⟨m, hm, hmc, hmo⟩ := h
          cases List.mem_cons.mp hm with
          | inl e => subst e; exact absurd hmo ho
          | inr r => exact ⟨m, r, hmc, hmo⟩
        simp [hc, ho, ih h']
    · have h' : ∃ m ∈ rest, m.covers p = true ∧ m.solid p = true := by
        obtain ⟨m, hm, hmc, hmo⟩ := h
        cases List.mem_cons.mp hm with
        | inl e => subst e; exact absurd hmc hc
        | inr r => exact ⟨m, r, hmc, hmo⟩
      simp [hc, ih h']

/-- Direct scanout: a top layer that covers every pixel opaquely is the output. -/
theorem fullscreen_opaque_is_output {P C : Type} (blend : C → C → C) (bg : P → C)
    (l : Layer P C) (ls : List (Layer P C))
    (hc : ∀ p, l.covers p = true) (ho : ∀ p, l.solid p = true) :
    compose blend bg (l :: ls) = l.color := by
  funext p
  simp [compose, hc p, ho p]

/-! ## D3. Start composition as late as the deadline allows

A frame started at `s` reads input and surface state up to `s` and must
finish (`s + r`, with `r` an upper bound on render time) by the vblank `v`.
Decision: start at `v - r`. Every feasible start reads a subset of what the
latest one reads, and the frame reaches the screen at the same vblank, so
the latest start loses nothing and delivers late events a whole frame
earlier. If `r` underestimates the real render time, the frame slips to the
next vblank: the estimate must be an upper bound (kept per output from
measured render times plus a margin). -/

theorem feasible_start_le (s r v : Nat) (h : s + r ≤ v) : s ≤ v - r := by omega

theorem latest_start_reads_more (t s r v : Nat) (hs : s + r ≤ v) (ht : t ≤ s) : t ≤ v - r := by
  omega

theorem latest_start_is_feasible (r v : Nat) (hr : r ≤ v) : (v - r) + r ≤ v := by omega

/-! ## D4. One aligned tick for every panel sensor

Panel widgets sample on periods `p i`. Decision: make every period a
multiple of one base tick `b` and align them to the same phase, so the
shell wakes only on multiples of `b` (at most `T / b` wakeups in a span `T`)
instead of on each widget's own schedule (up to the sum over widgets). -/

theorem aligned_ticks_share_base (b : Nat) (p : Nat → Nat) (hb : ∀ i, b ∣ p i)
    (t : Nat) (h : ∃ i, p i ∣ t) : b ∣ t := by
  obtain ⟨i, hi⟩ := h
  exact Nat.dvd_trans (hb i) hi

end Caelum
