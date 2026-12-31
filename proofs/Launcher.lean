/-
  Caelum launcher and its shared modules (icons, apps): the arguments behind
  three design decisions.
  Core Lean 4 only (no Mathlib).

  Check: lean proofs/Launcher.lean
-/

namespace CaelumLauncher

/-! ## 1. Icon lookup visits only the directories that hold the icon

`src/icons.rs`, `Theme::best`: KIconTheme (the user's Plasma) picks an
icon's directory by folding a step over the theme's directories in
`index.theme` order. A directory that does not hold the file leaves the
state unchanged (KDE `continue`s after its existence check). The GTK
`icon-theme.cache` lists, for one name, exactly the directories that hold
it, so the fold can run over that short list instead of all directories,
with one condition: the list must be visited in theme order. -/

/-- A step that ignores the elements failing `p` gives the same fold over
the filtered list. -/
theorem fold_skip_eq_fold_filter {σ α : Type} (step : σ → α → σ) (p : α → Bool)
    (hskip : ∀ s a, p a = false → step s a = s) :
    ∀ (l : List α) (s : σ), l.foldl step s = (l.filter p).foldl step s := by
  intro l
  induction l with
  | nil => intro s; rfl
  | cons a t ih =>
    intro s
    cases h : p a with
    | false => simp [List.foldl, List.filter, h, hskip s a h, ih]
    | true => simp [List.foldl, List.filter, h, ih]

/-- KIconTheme's update in `KIconThemePrivate::iconPath` (MatchBest):
state `(delta, best)`, candidate delta `dw = dirSize - requested`. The
candidate is skipped when it is not closer and would need upscaling (or the
current best already downscales). `none` stands for KDE's `-INT_MAX`. -/
def kdeStep (st : Option Int × Option Nat) (c : Nat × Int) : Option Int × Option Nat :=
  let (delta, best) := st
  let (dir, dw) := c
  match delta with
  | none => (some dw, some dir)
  | some d =>
    if dw.natAbs ≥ d.natAbs ∧ (dw < 0 ∨ d > 0) then (delta, best) else (some dw, some dir)

/-- Boundary: the fold is order-dependent. A 32 px request with a 48 px
directory (dw = +16) and a 22 px directory (dw = −10) ends on 22 px in one
order and on 48 px in the other, so visiting the cache's image list in its
own (hash) order would not reproduce KDE. The implementation sorts the
cache hits by theme-directory index before folding. -/
theorem kde_step_order_dependent :
    ([(48, 16), (22, -10)].foldl kdeStep (none, none)).2 = some 22 ∧
    ([(22, -10), (48, 16)].foldl kdeStep (none, none)).2 = some 48 := by
  decide

/-! ## 2. Usage ranking keeps a time-invariant key

`src/widgets/launcher/usage.rs`: "frequently used" and the usage term of
search ranking score each app by launches decayed by a half-life `h`:
`s(t) = Σᵢ 2^(tᵢ/h) / 2^(t/h)`. In units of half-lives the numerator
`N = Σᵢ 2^tᵢ` does not depend on `t`, and every app shares the
denominator, so the order of apps at any time is the order of `N`. The
ranking therefore never needs a decay pass or a timer; a launch at `t`
adds `2^t` to one app's `N`. (The program stores `log₂ N` as an `f64` and
adds with log-sum-exp; `log₂` is strictly monotone, so the order is the
same up to rounding of near-ties.) -/

theorem usage_order_time_invariant (na nb t : Nat) :
    na * 2 ^ t ≤ nb * 2 ^ t ↔ na ≤ nb :=
  Nat.mul_le_mul_right_iff (Nat.two_pow_pos t)

/-! ## 3. A keystroke rebuilds a bounded number of rows

`src/widgets/launcher.rs` shows every list (search results, all
applications, a category) as a wisp `VirtualList`, which builds rows
`⌊o/h⌋ ..< min(⌊(o+H)/h⌋ + 2, n)` for scroll offset `o`, row height `h`
and viewport height `H`. The rows built per rebuild are at most
`H/h + 3`, whatever the number of matches `n`: the per-keystroke tree is
bounded by the viewport, not by the app count. -/

theorem rows_built_bounded (o H h : Nat) (hh : 0 < h) :
    (o + H) / h + 2 - o / h ≤ H / h + 3 := by
  have h1 := Nat.div_add_mod o h
  have h2 := Nat.div_add_mod H h
  have h3 := Nat.div_add_mod (o + H) h
  have m1 := Nat.mod_lt o hh
  have m2 := Nat.mod_lt H hh
  have m3 := Nat.mod_lt (o + H) hh
  -- (o + H) / h ≤ o / h + H / h + 1
  have key : (o + H) / h ≤ o / h + H / h + 1 := by
    have : h * ((o + H) / h) < h * (o / h + H / h + 2) := by
      rw [Nat.mul_add, Nat.mul_add]
      omega
    have := Nat.lt_of_mul_lt_mul_left this
    omega
  generalize (o + H) / h = a at key ⊢
  generalize o / h = b at key ⊢
  generalize H / h = c at key ⊢
  omega

end CaelumLauncher
