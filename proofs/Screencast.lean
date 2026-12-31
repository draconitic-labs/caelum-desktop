/-
  Caelum screen-cast proofs.

  Each theorem backs one decision of the screen-cast path; the comment
  above it names the decision and the code that relies on it. Core Lean 4
  only, so `lean Screencast.lean` checks it with a plain toolchain.

  `ageUnion` and `unchanged_outside_union` repeat the definitions of
  `Caelum.lean` (D1) so this file checks on its own; the statements are
  identical.
-/

namespace Caelum.Screencast

/-! ## S1. Cast buffers are repaired with the union of damage since they were filled

The consumer hands buffers back in any order. Each cast buffer remembers the
source sequence number `k` whose pixels it holds; the source's frame `k + a`
is newer. Decision (`Journal::repair` in `caelum-screencast`): fill exactly
the union of the damage recorded after `k`. The theorem from `Caelum.lean`
covers any order of buffers, because only each buffer's own `k` enters it.

Paced casts skip source frames. A cast step then spans several source
steps, and its damage is the union over the skipped steps: that is the same
`ageUnion`, read over source sequence numbers rather than cast frames, so
the journal is kept per source, not per produced frame. -/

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

/-- Lower bound side: every pixel a correct update must write (the buffer
holds frame `k` and differs from frame `k + a` there) lies in the age union.
So writing the age union writes nothing beyond what exact damage forces,
and no algorithm that leaves pixels outside the union untouched can write
fewer pixels than those that actually changed. -/
theorem changed_pixels_in_union {P C : Type} (F : Nat → P → C) (D : Nat → P → Bool)
    (hD : ∀ j p, D (j + 1) p = false → F (j + 1) p = F j p) (k a : Nat) (p : P)
    (hne : F k p ≠ F (k + a) p) : ageUnion D k a p = true := by
  cases h : ageUnion D k a p with
  | true => rfl
  | false => exact absurd (unchanged_outside_union F D hD k a p h).symm hne

/-! ## S2. Pacing to the consumer's maximum frame rate

The output runs at 240 Hz; a consumer asks for at most `1 / p` frames per
unit time (often 30 or 60 Hz). Decision (`Pacer` in `caelum-screencast`):
send a frame only when there is damage, never sooner than `p` after the
last one, and when damage arrives too early, defer it to `last + p`
instead of dropping it. -/

/-- Produced frame times, earliest first, each at least `p` after the one before. -/
def Separated (p : Nat) : List Nat → Prop
  | [] => True
  | [_] => True
  | a :: b :: rest => a + p ≤ b ∧ Separated p (b :: rest)

/-- The span of a separated schedule: `n + 1` frames starting at `a` and
ending by `a + T` need `n * p ≤ T`. -/
theorem separated_span (p : Nat) :
    ∀ (l : List Nat) (a T : Nat), Separated p (a :: l) → (∀ x ∈ l, x ≤ a + T) →
      l.length * p ≤ T := by
  intro l
  induction l with
  | nil => intro a T _ _; simp
  | cons b l ih =>
    intro a T hs hle
    have hab : a + p ≤ b := hs.1
    have hrest : Separated p (b :: l) := hs.2
    have hb : b ≤ a + T := hle b (List.mem_cons_self ..)
    have hl : ∀ x ∈ l, x ≤ b + (a + T - b) := by
      intro x hx
      have := hle x (List.mem_cons_of_mem _ hx)
      omega
    have := ih b (a + T - b) hrest hl
    simp only [List.length_cons, Nat.succ_mul]
    omega

/-- Rate cap: in any window of length `T` the paced producer sends at most
`T / p + 1` frames, whatever the output's refresh rate and damage pattern. -/
theorem frames_in_window_le (p : Nat) (hp : 0 < p) (a T : Nat) (l : List Nat)
    (hs : Separated p (a :: l)) (hle : ∀ x ∈ l, x ≤ a + T) :
    (a :: l).length ≤ T / p + 1 := by
  have h := separated_span p l a T hs hle
  have : l.length ≤ T / p := (Nat.le_div_iff_mul_le hp).mpr h
  simp only [List.length_cons]
  omega

/-- When damage arrives at `t` and the last frame went out at `last`, the
deferring pacer sends at `max t (last + p)`. -/
def sendAt (p last t : Nat) : Nat := max t (last + p)

/-- The deferred frame keeps the spacing that `frames_in_window_le` needs. -/
theorem sendAt_spacing (p last t : Nat) : last + p ≤ sendAt p last t := by
  unfold sendAt; omega

/-- Freshness: damage that arrives after the last frame reaches the
consumer within `p`, never before it happened. -/
theorem sendAt_fresh (p last t : Nat) (h : last ≤ t) :
    t ≤ sendAt p last t ∧ sendAt p last t ≤ t + p := by
  unfold sendAt; omega

/-- A pacer that drops early damage instead of deferring it. -/
def dropAt (p last t : Nat) : Option Nat := if last + p ≤ t then some t else none

/-- Boundary: with `p = 2`, a frame sent at 0 and the screen's last change at
1, the dropping pacer never sends the change, so a static screen leaves the
consumer on a stale frame for good; the deferring pacer sends it at 2. -/
theorem dropping_loses_the_last_change : dropAt 2 0 1 = none ∧ sendAt 2 0 1 = 2 := by
  decide

/-! ## S3. A monitor cast copies the composed frame; it does not render the scene again

Per damaged pixel, count memory transfers. Copying (a blit) from the frame
the compositor has just composed for the monitor reads one pixel and writes
one. Rendering the scene again into the cast buffer, as KWin 6.8 does, reads
each of the `c` layers left at that pixel after culling and writes one.
Decision (the compositor's side of the cast): blit. -/

def blitCost (n : Nat) : Nat := 2 * n

def rerenderCost (cs : List Nat) : Nat := (cs.map (· + 1)).foldr (· + ·) 0

theorem blit_le_rerender (cs : List Nat) (h : ∀ c ∈ cs, 1 ≤ c) :
    blitCost cs.length ≤ rerenderCost cs := by
  unfold blitCost rerenderCost
  induction cs with
  | nil => simp
  | cons c cs ih =>
    have hc : 1 ≤ c := h c (List.mem_cons_self ..)
    have ih' := ih (fun x hx => h x (List.mem_cons_of_mem _ hx))
    simp only [List.length_cons, List.map_cons, List.foldr_cons]
    omega

/-- Boundary: a pixel no layer covers costs the re-render one write (the
clear) and the blit two transfers. Caelum's desktop layer always covers the
whole output, so this case does not arise on a monitor cast. -/
theorem rerender_wins_on_bare_pixel : rerenderCost [0] < blitCost 1 := by
  decide

end Caelum.Screencast
