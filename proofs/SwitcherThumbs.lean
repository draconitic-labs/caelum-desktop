/-!
# Switcher thumbnails,

Lean 4.36.0, core only (no Mathlib). Check with
`lean proofs/SwitcherThumbs.lean` (exit 0, no `sorry`,
no axioms beyond Lean's own).

Each block names the program expression it justifies and the decision it
supports. Texels and pixels are counted as natural numbers; the shader works
in floating point.
-/

namespace SwitcherThumbs

/-! ## T1. An exact area average must read every texel of the footprint

Program: the fragment shader `AREA_FRAG` in `crates/caelum-comp/src/wm/thumb.rs`
averages every texel of an output pixel's footprint. Decision: no exact
downscale can read less, so the only freedom left is how many texels one
fetch returns (T2) and whether a result is reused across frames (T4).

A reader that looks only at the texels listed in `S` is modelled by an
output that depends only on the values there (`SeesOnly`). The footprint has
`n` texels, `0 … n-1`; an exact box filter returns their sum (the average is
the sum over a fixed divisor, so the two carry the same information). -/

/-- `f 0 + … + f (n-1)`. -/
def sumTo (f : Nat → Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => sumTo f n + f n

/-- The output of `A` depends only on the texels in `S`. -/
def SeesOnly (S : List Nat) (A : (Nat → Nat) → Nat) : Prop :=
  ∀ f g : Nat → Nat, (∀ i ∈ S, f i = g i) → A f = A g

/-- One bright texel at `i`, the adversary's input. -/
def spike (i : Nat) : Nat → Nat := fun j => if j = i then 1 else 0

theorem sumTo_zero (n : Nat) : sumTo (fun _ => 0) n = 0 := by
  induction n with
  | zero => rfl
  | succ n ih => simp [sumTo, ih]

theorem sumTo_spike (i n : Nat) : sumTo (spike i) n = if i < n then 1 else 0 := by
  induction n with
  | zero => simp [sumTo]
  | succ n ih =>
    simp only [sumTo, ih, spike]
    by_cases h : i < n
    · have h1 : i < n + 1 := by omega
      have h2 : n ≠ i := by omega
      simp [h, h1, h2]
    · by_cases h3 : i = n
      · subst h3; simp
      · have h4 : ¬ i < n + 1 := by omega
        have h5 : n ≠ i := by omega
        simp [h, h4, h5]

/-- Lower bound: a reader that is exact for every input reads every texel
of the footprint. The smallest counterexample to skipping texel `i` is the
all-zero footprint against the one with a single 1 at `i`. -/
theorem exact_sum_reads_all (n : Nat) (S : List Nat) (A : (Nat → Nat) → Nat)
    (hA : SeesOnly S A) (exact : ∀ f, A f = sumTo f n) : ∀ i, i < n → i ∈ S := by
  intro i hi
  apply Classical.byContradiction
  intro hni
  have agree : ∀ j ∈ S, (fun _ => (0 : Nat)) j = spike i j := by
    intro j hj
    have hji : j ≠ i := fun e => hni (e ▸ hj)
    simp [spike, hji]
  have h := hA _ _ agree
  rw [exact, exact, sumTo_zero, sumTo_spike] at h
  simp [hi] at h

/-! ## T2. Each bilinear fetch returns at most four texels, so ≥ n/4 fetches

Program: `AREA_FRAG` reads through the texture unit's bilinear filter. One
fetch combines a 2×2 block, at most four texels. By T1 every texel of the
footprint must reach the output through some fetch. -/

/-- If every `i < n` occurs in `L`, then `L` has at least `n` entries. -/
theorem cover_le_length : ∀ (n : Nat) (L : List Nat), (∀ i, i < n → i ∈ L) → n ≤ L.length
  | 0, _, _ => Nat.zero_le _
  | n + 1, L, h => by
    have hn : n ∈ L := h n (by omega)
    have rest : ∀ i, i < n → i ∈ L.erase n := by
      intro i hi
      exact (List.mem_erase_of_ne (by omega)).mpr (h i (by omega))
    have ih := cover_le_length n (L.erase n) rest
    rw [List.length_erase_of_mem hn] at ih
    have := List.length_pos_of_mem hn
    omega

theorem flatten_length_le (F : List (List Nat)) (h4 : ∀ t ∈ F, t.length ≤ 4) :
    (F.flatMap id).length ≤ 4 * F.length := by
  induction F with
  | nil => simp
  | cons t F ih =>
    simp only [List.flatMap_cons, List.length_append, id, List.length_cons]
    have ht := h4 t (by simp)
    have hF := ih (fun u hu => h4 u (by simp [hu]))
    omega

/-- Lower bound on fetches: covering `n` texels with fetches of at most four
texels takes at least `n / 4` fetches (`n ≤ 4 · fetches`). -/
theorem fetches_lower_bound (n : Nat) (F : List (List Nat))
    (h4 : ∀ t ∈ F, t.length ≤ 4) (cover : ∀ i, i < n → ∃ t ∈ F, i ∈ t) :
    n ≤ 4 * F.length := by
  have hall : ∀ i, i < n → i ∈ F.flatMap id := by
    intro i hi
    obtain ⟨t, ht, hit⟩ := cover i hi
    exact List.mem_flatMap.mpr ⟨t, ht, hit⟩
  exact Nat.le_trans (cover_le_length n _ hall) (flatten_length_le F h4)

/-! ## T3. The paired-tap filter attains the bound

Program: `AREA_FRAG` places `taps = ⌈k/2⌉` bilinear taps per axis across a
footprint of `k` texels, tap `j` at the centre of texels `2j` and `2j+1`
(from the footprint's left edge). For an even `k = 2m` each tap is the exact
mean of one 2×2 block and the blocks partition the footprint, so the sum is
exact with `m·m` fetches per output pixel: `a·b·m·m` fetches for an
`(2m·a) × (2m·b)` window, a quarter of its texels (T2's bound). -/

/-- 1-D: the taps `j < m` cover texels `2j, 2j+1`, every texel of a `2m`
footprint exactly once (`j = t / 2`). -/
theorem pair_taps_cover (m t : Nat) (ht : t < 2 * m) :
    ∃ j, j < m ∧ (t = 2 * j ∨ t = 2 * j + 1) :=
  ⟨t / 2, by omega, by omega⟩

theorem pair_taps_unique (j j' t : Nat) (h : t = 2 * j ∨ t = 2 * j + 1)
    (h' : t = 2 * j' ∨ t = 2 * j' + 1) : j = j' := by
  omega

/-- 2-D count: fetches × 4 = texels. -/
theorem taps_total (a b m : Nat) :
    4 * ((a * b) * (m * m)) = (2 * m * a) * (2 * m * b) := by
  simp only [Nat.mul_comm, Nat.mul_assoc, Nat.mul_left_comm]

/-! ## T4. Direct filtering against a cached thumbnail: the crossover

The strongest alternative keeps a `P`-pixel thumbnail texture per window
(one area-filtered pass of `P·q` fetches and `P` writes when the window
commits), then samples it with `P` fetches per redraw. Direct filtering
(the choice) spends `P·q` fetches per redraw and keeps nothing.
`q = m·m ≥ 4` taps per pixel at the switcher's scales (k ≥ 4).

Over `R` redraws of a thumbnail whose window did not commit:
direct `R·P·q`, cached `P·q + P + R·P`. -/

def direct (R P q : Nat) : Nat := R * P * q
def cached (R P q : Nat) : Nat := P * q + P + R * P

/-- The first draw (the one that happens when the switcher appears, and the
one after every commit) is never worse direct. -/
theorem direct_first_draw (P q : Nat) : direct 1 P q ≤ cached 1 P q := by
  simp only [direct, cached, Nat.one_mul]
  omega

/-- A second redraw without a commit already favours the cache when
`q ≥ 4`: the default is decided by absolute cost, not by
this count. -/
theorem cache_wins_on_redraw (R P q : Nat) (hR : 2 ≤ R) (hq : 4 ≤ q) (hP : 0 < P) :
    cached R P q < direct R P q := by
  simp only [direct, cached]
  -- R·P·q ≥ R·P·4 and P·q + P + R·P < R·P·q, rewritten over P.
  have h1 : P * q + P + R * P = P * (q + 1 + R) := by
    simp only [Nat.mul_add, Nat.mul_one, Nat.mul_comm]
  have h2 : R * P * q = P * (R * q) := by
    simp only [Nat.mul_comm, Nat.mul_left_comm]
  rw [h1, h2]
  apply Nat.mul_lt_mul_of_pos_left _ hP
  -- q + 1 + R < R * q: R*q = q + (R-1)*q ≥ q + 4(R-1) ≥ q + R + 2.
  have h3 : R * q = q + (R - 1) * q := by
    have : R = (R - 1) + 1 := by omega
    conv => lhs; rw [this]
    simp only [Nat.add_mul, Nat.one_mul, Nat.add_comm]
  have h4 : (R - 1) * 4 ≤ (R - 1) * q := Nat.mul_le_mul_left _ hq
  omega

/-! ## T5. Thumbnail grid columns never divide by zero

Program: `columns` in `crates/caelum-comp/src/wm/switcher.rs`, a port of the
greedy `gridColumns` / `columnCountRecursion` of KWin's `thumbnail_grid`
switcher (`/usr/share/kwin/tabbox/thumbnail_grid/contents/ui/main.qml`).
QML evaluates `count % c` and `count / c` with `c` reaching down to
`prevC - 1`; in Rust a zero divisor panics. The guard `prevC² ≤ count + d`
comes first (short-circuit), and it holds whenever `prevC ≤ 1`, so every
division happens with `c ≥ 1`. The result lies in `[1, c₀]`.

`tooTall c` stands for `maxHeight < ⌈count / c⌉ · cellHeight`; it is only
evaluated after the first guard failed. -/

def recCols (count : Nat) (tooTall : Nat → Bool) :
    (fuel prevC best prevDiff : Nat) → Nat
  | 0, _, best, _ => best
  | fuel + 1, prevC, best, prevDiff =>
    if prevC * prevC ≤ count + prevDiff then best
    else if tooTall (prevC - 1) then best
    else if count % (prevC - 1) = 0 then prevC - 1
    else
      let diff := (prevC - 1) - count % (prevC - 1)
      if diff < prevDiff then recCols count tooTall fuel (prevC - 1) (prevC - 1) diff
      else recCols count tooTall fuel (prevC - 1) best diff

/-- Past the first guard the divisor `prevC - 1` is at least 1. -/
theorem divisor_pos (count prevC d : Nat) (hc : 1 ≤ count)
    (h : ¬ prevC * prevC ≤ count + d) : 1 ≤ prevC - 1 := by
  cases prevC with
  | zero => simp at h
  | succ p =>
    cases p with
    | zero => simp at h; omega
    | succ q => omega

/-- The recursion returns a column count in `[1, B]` when it starts with
`best ∈ [1, B]` and `prevC ≤ B`. -/
theorem recCols_bounds (count : Nat) (tooTall : Nat → Bool) (hc : 1 ≤ count) :
    ∀ (fuel prevC best d B : Nat), 1 ≤ best → best ≤ B → prevC ≤ B →
      1 ≤ recCols count tooTall fuel prevC best d ∧
        recCols count tooTall fuel prevC best d ≤ B
  | 0, _, best, _, _, h1, h2, _ => by simp [recCols]; omega
  | fuel + 1, prevC, best, d, B, h1, h2, h3 => by
    simp only [recCols]
    by_cases g1 : prevC * prevC ≤ count + d
    · simp [g1]; omega
    · have hpos := divisor_pos count prevC d hc g1
      simp only [g1, ite_false]
      by_cases g2 : tooTall (prevC - 1) = true
      · simp [g2]; omega
      · simp only [g2]
        by_cases g3 : count % (prevC - 1) = 0
        · simp [g3]; omega
        · simp only [g3, ite_false]
          by_cases g4 : (prevC - 1) - count % (prevC - 1) < d
          · simp only [g4, ite_true]
            exact recCols_bounds count tooTall hc fuel _ _ _ B hpos (by omega) (by omega)
          · simp only [g4, ite_false]
            exact recCols_bounds count tooTall hc fuel _ _ _ B h1 h2 (by omega)

/-- The top level: `c₀ = min(count, maxCols)`. With `maxCols = 0` (an output
narrower than one cell) QML would take `count % 0`; the program clamps
`maxCols` to at least 1, and then `c₀ ≥ 1`. -/
theorem first_columns_pos (count maxCols : Nat) (hc : 1 ≤ count) (hm : 1 ≤ maxCols) :
    1 ≤ min count maxCols := by
  simp only [Nat.min_def]; split <;> omega

/-- Every window gets a cell: `rows = ⌈count / cols⌉` rows of `cols`. -/
theorem rows_hold_all (count cols : Nat) (h : 1 ≤ cols) :
    count ≤ cols * ((count + cols - 1) / cols) := by
  have := Nat.div_add_mod (count + cols - 1) cols
  have := Nat.mod_lt (count + cols - 1) (by omega : cols > 0)
  omega

end SwitcherThumbs
