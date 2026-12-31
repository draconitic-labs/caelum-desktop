/-
Shell costs.

§1 The GPU temperature is read from the driver's shared page (RUSD,
`crates/caelum-shell/src/sensors/gpu/rusd.rs`) under the driver's sequence
rule: load the slot's timestamp, load the value, load the timestamp again,
and accept when both loads agree (`judge`, `Device::read`). This file proves
that rule sound for a model of the writer, and shows which writer property
it needs.

§2 Frame callbacks only for presents in a burst (wisp's Wayland
`present`, `PACE` = 50 ms): the same present moments for timer-driven
presents, with no callback; bursts still paced; the boundary where the
threshold is too small.

Lean 4.36.0, core only. Check: `lean proofs/ShellCosts.lean`.
-/

/-! ## 1. The sequence rule

A run of the slot, step by step. `ts n` and `val n` are the timestamp and
the value at step `n`; `busy` is the "write in progress" mark
(`RUSD_TIMESTAMP_WRITE_IN_PROGRESS`). `pubs n` counts the timestamps
published by step `n`; publication number `c` carries timestamp `T c`.

The writer (`RusdWriteData`-like, in the firmware): mark `busy`, change the
value, publish the next timestamp. As properties of a run:

* `pubs` grows by at most one per step;
* a timestamp that is not `busy` is the latest publication's;
* `busy` stays until the next publication;
* the value changes only between two `busy` steps;
* publications carry distinct timestamps (`T` injective), none `busy`.
-/

structure Run where
  ts : Nat → Nat
  val : Nat → Int
  pubs : Nat → Nat
  T : Nat → Nat
  busy : Nat

structure Writer (r : Run) : Prop where
  step : ∀ n, r.pubs (n + 1) = r.pubs n ∨ r.pubs (n + 1) = r.pubs n + 1
  latest : ∀ n, r.ts n ≠ r.busy → r.ts n = r.T (r.pubs n)
  stays : ∀ n, r.ts n = r.busy → r.pubs (n + 1) = r.pubs n → r.ts (n + 1) = r.busy
  quiet : ∀ n, r.val (n + 1) ≠ r.val n → r.ts n = r.busy ∧ r.ts (n + 1) = r.busy
  distinct : ∀ a b, r.T a = r.T b → a = b

theorem pubs_mono (r : Run) (w : Writer r) (a d : Nat) : r.pubs a ≤ r.pubs (a + d) := by
  induction d with
  | zero => exact Nat.le_refl _
  | succ d ih =>
    rcases w.step (a + d) with h | h
    · rw [Nat.add_succ, h]; exact ih
    · rw [Nat.add_succ, h]; exact Nat.le_succ_of_le ih

/-- Two equal, non-`busy` timestamp loads: no publication between them. -/
theorem no_publication_between (r : Run) (w : Writer r) (i j : Nat)
    (hi : r.ts i ≠ r.busy) (he : r.ts i = r.ts j) :
    r.pubs i = r.pubs j := by
  have hj : r.ts j ≠ r.busy := he ▸ hi
  apply w.distinct
  rw [← w.latest i hi, ← w.latest j hj, he]

theorem pubs_const (r : Run) (w : Writer r) (i j n : Nat) (hin : i ≤ n) (hnj : n ≤ j)
    (hc : r.pubs i = r.pubs j) : r.pubs n = r.pubs i := by
  have h1 := pubs_mono r w i (n - i)
  have h2 := pubs_mono r w n (j - n)
  rw [Nat.add_sub_cancel' hin] at h1
  rw [Nat.add_sub_cancel' hnj] at h2
  omega

/-- `busy` at any step before `j`, with no publication up to `j`, is still
`busy` at `j`. -/
theorem busy_until (r : Run) (w : Writer r) (n j : Nat) (hnj : n ≤ j)
    (hc : ∀ m, n ≤ m → m < j → r.pubs (m + 1) = r.pubs m) (hb : r.ts n = r.busy) :
    r.ts j = r.busy := by
  induction j with
  | zero =>
    have : n = 0 := by omega
    subst this; exact hb
  | succ j ih =>
    rcases Nat.lt_or_ge j n with h | h
    · have : n = j + 1 := by omega
      subst this; exact hb
    · have hj := ih h (fun m h1 h2 => hc m h1 (by omega))
      exact w.stays j hj (hc j h (by omega))

/-- **The rule is sound.** If the timestamp loads at `i` and `j` agree and
are not `busy`, every value load in between (`k`) saw the value of step `i`:
the copy is untorn. -/
theorem sequence_rule_untorn (r : Run) (w : Writer r) (i k j : Nat)
    (hik : i ≤ k) (hkj : k ≤ j) (hi : r.ts i ≠ r.busy) (he : r.ts i = r.ts j) :
    r.val k = r.val i := by
  have hc := no_publication_between r w i j hi he
  have hconst : ∀ n, i ≤ n → n ≤ j → r.pubs n = r.pubs i :=
    fun n h1 h2 => pubs_const r w i j n h1 h2 hc
  have hj : r.ts j ≠ r.busy := he ▸ hi
  -- No step in `i..j` is `busy`.
  have hnb : ∀ n, i ≤ n → n ≤ j → r.ts n ≠ r.busy := by
    intro n h1 h2 hb
    apply hj
    apply busy_until r w n j h2 _ hb
    intro m hm1 hm2
    rw [hconst (m + 1) (by omega) (by omega), hconst m (by omega) (by omega)]
  -- So the value never changes in `i..j`.
  have hv : ∀ d, i + d ≤ j → r.val (i + d) = r.val i := by
    intro d
    induction d with
    | zero => intro _; rfl
    | succ d ih =>
      intro hd
      have h := ih (by omega)
      rw [← h]
      apply Classical.byContradiction
      intro hne
      exact hnb (i + d) (by omega) (by omega) (w.quiet (i + d) hne).1
  have := hv (k - i) (by omega)
  rwa [Nat.add_sub_cancel' hik] at this

/-- Boundary: the rule needs distinct timestamps. A writer that publishes the
same timestamp twice can change the value between two equal loads, and the
reader accepts a value it never saw whole: step 0 publishes 7 with value 1,
steps 1-2 are `busy` (value becomes 2), step 3 publishes 7 again. Loads at 0
and 3 agree; the load at 2 saw value 2, not 1. RUSD's polled timestamps are
write times in nanoseconds, which do not repeat; that is the property the
shell relies on (and checks for recency, `judge`). -/
theorem repeated_timestamp_breaks_it :
    let ts : Nat → Nat := fun n => if n = 1 ∨ n = 2 then 0 else 7
    let val : Nat → Int := fun n => if n = 0 then 1 else 2
    ts 0 = ts 3 ∧ ts 0 ≠ 0 ∧ val 2 ≠ val 0 := by
  decide

/-! ## 2. Frame callbacks only for bursts

wisp asked the compositor for a frame callback with every present
(`wl_surface.frame`); the next present waited for its `done`. The callback
paces bursts (input, animation) to the display's refresh interval `R`. A
timer-driven present (a monitor sample, a cat step) comes long after the
last one, and its callback's `done` is a wakeup that changes nothing.

`t n` is when present `n` is wanted (times in µs, increasing); a present
cannot happen before the previous one. Always pacing (`paced`): present
`n + 1` waits for the `done` of present `n`, at the latest `R` after it.
Pacing bursts only (`lazy`, the rule built into wisp's Wayland backend):
present `n + 1` asks for a callback only when it follows present `n` by
less than `S`; then present `n + 2` waits for its `done`. -/

/-- Always pacing: worst-case `done` exactly `R` after each present. -/
def paced (t : Nat → Nat) (R : Nat) : Nat → Nat
  | 0 => t 0
  | n + 1 => max (t (n + 1)) (paced t R n + R)

/-- Pacing bursts only. Present 0 has no predecessor, so no callback. -/
def lazy (t : Nat → Nat) (R S : Nat) : Nat → Nat
  | 0 => t 0
  | 1 => max (t 1) (t 0)
  | n + 2 =>
    if lazy t R S (n + 1) < lazy t R S n + S then max (t (n + 2)) (lazy t R S (n + 1) + R)
    else max (t (n + 2)) (lazy t R S (n + 1))

/-- With wants at least `G ≥ R` apart, pacing never delays a present. -/
theorem paced_sparse_is_on_time (t : Nat → Nat) (R G : Nat) (hR : R ≤ G)
    (gap : ∀ n, t n + G ≤ t (n + 1)) : ∀ n, paced t R n = t n := by
  intro n
  induction n with
  | zero => rfl
  | succ n ih =>
    show max (t (n + 1)) (paced t R n + R) = t (n + 1)
    rw [ih]
    have := gap n
    omega

/-- **Same output.** With wants at least `G` apart, `R ≤ G` and `S ≤ G`
(timer-driven presents: `G` is 500 ms or the cat's step, `S` = `PACE`
= 50 ms, `R` one refresh), pacing bursts only presents at exactly the same
moments as always pacing: the dropped callbacks never delayed anything. -/
theorem lazy_sparse_same_moments (t : Nat → Nat) (R S G : Nat) (hR : R ≤ G) (hS : S ≤ G)
    (gap : ∀ n, t n + G ≤ t (n + 1)) : ∀ n, lazy t R S n = paced t R n := by
  have on_time : ∀ n, lazy t R S n = t n ∧ lazy t R S (n + 1) = t (n + 1) := by
    intro n
    induction n with
    | zero =>
      refine ⟨rfl, ?_⟩
      show max (t 1) (t 0) = t 1
      have g : t 0 + G ≤ t 1 := gap 0
      omega
    | succ n ih =>
      refine ⟨ih.2, ?_⟩
      show (if lazy t R S (n + 1) < lazy t R S n + S then max (t (n + 2)) (lazy t R S (n + 1) + R)
        else max (t (n + 2)) (lazy t R S (n + 1))) = t (n + 2)
      rw [ih.1, ih.2]
      have g1 : t n + G ≤ t (n + 1) := gap n
      have g2 : t (n + 1) + G ≤ t (n + 2) := gap (n + 1)
      split <;> omega
  intro n
  rw [(on_time n).1, paced_sparse_is_on_time t R G hR gap n]

/-- The callbacks lazy pacing asks for: none when wants are `S` apart. -/
def callbacks (q : Nat → Nat) (S : Nat) (n : Nat) : Nat :=
  ((List.range n).filter (fun i => q (i + 1) < q i + S)).length

theorem lazy_sparse_no_callbacks (t : Nat → Nat) (R S G : Nat) (hR : R ≤ G) (hS : S ≤ G)
    (gap : ∀ n, t n + G ≤ t (n + 1)) (n : Nat) : callbacks (lazy t R S) S n = 0 := by
  have h : ∀ i, lazy t R S i = t i := fun i =>
    (lazy_sparse_same_moments t R S G hR hS gap i).trans (paced_sparse_is_on_time t R G hR gap i)
  unfold callbacks
  rw [List.length_eq_zero_iff, List.filter_eq_nil_iff]
  intro i _
  rw [h, h]
  have := gap i
  simp only [decide_eq_true_eq]
  omega

theorem lazy_mono (t : Nat → Nat) (R S : Nat) : ∀ n, lazy t R S n ≤ lazy t R S (n + 1) := by
  intro n
  match n with
  | 0 => show t 0 ≤ max (t 1) (t 0); omega
  | n + 1 =>
    show lazy t R S (n + 1) ≤ (if lazy t R S (n + 1) < lazy t R S n + S then
      max (t (n + 2)) (lazy t R S (n + 1) + R) else max (t (n + 2)) (lazy t R S (n + 1)))
    split <;> omega

/-- **Bursts stay paced.** With `R ≤ S`, any two presents two apart are at
least `R` apart: never three presents within one refresh interval (at most
one present more than always pacing allows, at a burst's start). -/
theorem lazy_paces_bursts (t : Nat → Nat) (R S : Nat) (hS : R ≤ S) :
    ∀ n, lazy t R S n + R ≤ lazy t R S (n + 2) := by
  intro n
  show lazy t R S n + R ≤ (if lazy t R S (n + 1) < lazy t R S n + S then
    max (t (n + 2)) (lazy t R S (n + 1) + R) else max (t (n + 2)) (lazy t R S (n + 1)))
  have m := lazy_mono t R S n
  split <;> omega

/-- Boundary: without `R ≤ S` a burst escapes pacing: wants every 1 µs,
`R = 10`, `S = 1`: presents 0, 1, 2 at 0, 1, 2, three within one interval. -/
theorem small_threshold_unpaced :
    lazy (fun n => n) 10 1 0 = 0 ∧ lazy (fun n => n) 10 1 1 = 1 ∧ lazy (fun n => n) 10 1 2 = 2 := by
  decide
