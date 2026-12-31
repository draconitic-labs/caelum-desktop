/-
  caelum-comp design proofs.

  Self-contained: `Layer` and `compose` repeat the definitions in
  `Caelum.lean` (D2) word for word, so `lean Comp.lean` checks this file
  with a plain toolchain and no Lake project. Core Lean 4 only.
-/

namespace CaelumComp

structure Layer (P C : Type) where
  covers : P → Bool
  solid : P → Bool
  color : P → C

/-- Top-first composition over a background (as `Caelum.compose`). -/
def compose {P C : Type} (blend : C → C → C) (bg : P → C) : List (Layer P C) → P → C
  | [], p => bg p
  | l :: ls, p =>
    if l.covers p then
      if l.solid p then l.color p else blend (l.color p) (compose blend bg ls p)
    else compose blend bg ls p

/-- As `Caelum.below_opaque_irrelevant`. -/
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

/-- A layer that does not cover `p` has no effect at `p`, wherever it sits. -/
theorem uncovered_transparent {P C : Type} (blend : C → C → C) (bg : P → C)
    (pre post : List (Layer P C)) (l : Layer P C) (p : P) (h : l.covers p = false) :
    compose blend bg (pre ++ l :: post) p = compose blend bg (pre ++ post) p := by
  induction pre with
  | nil => simp [compose, h]
  | cons m rest ih => simp only [List.cons_append, compose, ih]

/-! ## K1. A hidden surface's commit changes nothing on screen

Decision (frame callbacks, C2): a surface whose every pixel lies under
opaque layers above it can change its content freely without changing the
output, so it needs no frame callback for display purposes and its commits
produce no damage. Only a slow keepalive is sent, so the client does not
stall. The condition is on *coverage*: the surface keeps the pixels it
covers (same size, same place). -/

theorem hidden_commit_invisible {P C : Type} (blend : C → C → C) (bg : P → C)
    (pre post : List (Layer P C)) (l l' : Layer P C)
    (hcov : ∀ p, l'.covers p = l.covers p)
    (hidden : ∀ p, l.covers p = true → ∃ m ∈ pre, m.covers p = true ∧ m.solid p = true) :
    compose blend bg (pre ++ l :: post) = compose blend bg (pre ++ l' :: post) := by
  funext p
  cases hc : l.covers p with
  | true => exact below_opaque_irrelevant blend bg bg pre (l :: post) (l' :: post) p (hidden p hc)
  | false =>
    rw [uncovered_transparent blend bg pre post l p hc,
        uncovered_transparent blend bg pre post l' p ((hcov p).trans hc)]

/-- Boundary: a hidden surface that grows past its cover becomes visible.
One opaque layer covers pixel `false` only; the hidden surface covered
`false` only and now covers both pixels. Pixel `true` changes, so the
visibility test must be re-run whenever geometry changes (the damage
tracker does this on every render; a commit alone is not enough to skip
it). -/
theorem grown_hidden_surface_visible :
    let cover : Layer Bool Nat := ⟨fun p => !p, fun _ => true, fun _ => 1⟩
    let before : Layer Bool Nat := ⟨fun p => !p, fun _ => true, fun _ => 2⟩
    let after : Layer Bool Nat := ⟨fun _ => true, fun _ => true, fun _ => 2⟩
    compose (fun a _ => a) (fun _ => 0) ([cover] ++ before :: []) true ≠
      compose (fun a _ => a) (fun _ => 0) ([cover] ++ after :: []) true := by
  simp [compose]

/-! ## K2. The keepalive bounds what a hidden client can render

Decision: frame callbacks to a surface with no primary output are sent at
most once per `k` (the keepalive period). If consecutive sends are at
least `k` apart, `n + 1` sends span at least `n * k`; so within any window
of length `T` a hidden client gets at most `T / k + 1` callbacks, and a
client that renders on callbacks renders at most that many frames. -/

theorem throttled_sends_spread (k : Nat) (t : Nat → Nat) (h : ∀ i, t i + k ≤ t (i + 1)) :
    ∀ n, t 0 + n * k ≤ t n := by
  intro n
  induction n with
  | zero => simp
  | succ n ih =>
    have := h n
    rw [Nat.succ_mul]
    omega

theorem throttled_sends_bound (k T a : Nat) (t : Nat → Nat) (h : ∀ i, t i + k ≤ t (i + 1))
    (n : Nat) (h0 : a ≤ t 0) (hn : t n ≤ a + T) : n * k ≤ T := by
  have := throttled_sends_spread k t h n
  omega

/-! ## K3. Render on demand

Decision: an output is repainted only after something that can change it
(a commit, a pointer move, a layout change), never on a free-running
timer. If the output's state at frame `j + 1` equals its state at frame
`j` whenever no event arrived in between, the composed image is a function
of the state and so is unchanged: a free-running repaint draws an image
equal to the one already shown. -/

theorem idle_frame_redundant {S I : Type} (render : S → I) (step : S → Bool → S)
    (quiet : ∀ s, step s false = s) (s : S) :
    render (step s false) = render s := by
  rw [quiet]

end CaelumComp
