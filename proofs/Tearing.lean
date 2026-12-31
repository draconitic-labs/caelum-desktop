/-
  Tearing mode (async page flips) for caelum-comp (T1–T6).

  Core Lean 4 only (checked with Lean 4.36.0):
      lean proofs/Tearing.lean
  Times are natural numbers in one fixed unit (the program uses
  `Duration`, integer nanoseconds), so no rounding argument is needed.
-/

namespace Tearing

/-! ## T1. What an async flip saves

The vblank grid is `0, T, 2T, …`. A frame ready at `c` is shown under
vsync at the first grid point `≥ c`; an async flip shows it at `c`. -/

/-- The first vblank at or after `c` (grid period `T > 0`). -/
def nextVblank (T c : Nat) : Nat := T * ((c + T - 1) / T)

/-- Vsync never shows a frame earlier than async, and never a whole
period later: the saving `nextVblank T c - c` lies in `[0, T)`. -/
theorem next_vblank_bounds (T c : Nat) (hT : 0 < T) :
    c ≤ nextVblank T c ∧ nextVblank T c < c + T := by
  have hd := Nat.div_add_mod (c + T - 1) T
  have hm := Nat.mod_lt (c + T - 1) hT
  unfold nextVblank
  constructor <;> omega

/-- `∑_{c < n} f c`. -/
def sumTo (f : Nat → Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => sumTo f n + f n

/-- The wait of a frame ready at phase `c` of one period. -/
def phaseWait (T c : Nat) : Nat := (T - c) % T

theorem phaseWait_zero (T : Nat) : phaseWait T 0 = 0 := by
  simp [phaseWait, Nat.mod_self]

theorem phaseWait_pos (T c : Nat) (h1 : 0 < c) (h2 : c < T) : phaseWait T c = T - c := by
  unfold phaseWait
  exact Nat.mod_eq_of_lt (by omega)

/-- Closed form of the partial sums (`2·S n + n² + 2T = 2Tn + n` for `1 ≤ n ≤ T`). -/
theorem phaseWait_partial (T : Nat) :
    ∀ n, 1 ≤ n → n ≤ T →
      2 * sumTo (phaseWait T) n + n * n + 2 * T = 2 * T * n + n := by
  intro n
  induction n with
  | zero => intro h; omega
  | succ k ih =>
    intro _ hk
    by_cases k0 : k = 0
    · subst k0
      simp [sumTo, phaseWait_zero]
      omega
    · have ih' := ih (by omega) (by omega)
      have hw := phaseWait_pos T k (by omega) (by omega)
      have sq : (k + 1) * (k + 1) = k * k + 2 * k + 1 := by
        simp [Nat.add_mul, Nat.mul_add]; omega
      have lin : 2 * T * (k + 1) = 2 * T * k + 2 * T := by rw [Nat.mul_succ]
      simp only [sumTo, hw]
      omega

/-- Over the `T` equally likely phases of one period, the waits vsync adds
sum to `T(T−1)/2`: the mean saving of an async flip is `(T−1)/2`. -/
theorem grid_wait_sum (T : Nat) (hT : 0 < T) :
    2 * sumTo (phaseWait T) T = T * (T - 1) := by
  have h := phaseWait_partial T T (by omega) (Nat.le_refl T)
  have e : T * (T - 1) = T * T - T := by rw [Nat.mul_sub_one]
  have e2 : 2 * T * T = 2 * (T * T) := by rw [Nat.mul_assoc]
  have le : T ≤ T * T := Nat.le_mul_self T
  omega

/-! ## T2. Under tearing, start at the commit

With async flips the frame started at `s ≥ c` (the fullscreen surface's
commit) is on screen at `s + r`: the delay from the commit is
`(s − c) + r`, least at `s = c`. The C4 rule (start at `v − r̂`) only
helps when there is a vblank to meet. -/

def tearDelay (s c r : Nat) : Nat := (s - c) + r

theorem start_at_commit_least_delay (s c r : Nat) (h : c ≤ s) :
    tearDelay c c r ≤ tearDelay s c r ∧ (tearDelay c c r = tearDelay s c r → s = c) := by
  unfold tearDelay
  constructor <;> omega

/-! ## T3. Pacing every other cause

Causes other than the fullscreen surface (pointer motion, other
surfaces) start no earlier than one period after the previous frame
start: `s (i+1) ≥ s i + T`. -/

theorem paced_starts_spread (s : Nat → Nat) (T : Nat) (h : ∀ i, s i + T ≤ s (i + 1)) :
    ∀ n, s 0 + n * T ≤ s n := by
  intro n
  induction n with
  | zero => simp
  | succ k ih =>
    have := h k
    rw [Nat.succ_mul]
    omega

/-- In any span `W` that holds `n + 1` paced starts, `n·T ≤ W`: at most
`W/T + 1` such frames, whatever the rate of the events behind them
(a 1000 Hz mouse at `T` = 4.17 ms costs at most 240 frames a second). -/
theorem paced_count_bound (s : Nat → Nat) (T a W n : Nat) (h : ∀ i, s i + T ≤ s (i + 1))
    (h0 : a ≤ s 0) (hn : s n ≤ a + W) : n * T ≤ W := by
  have := paced_starts_spread s T h n
  omega

/-! ## T4. Async requests are legal when one writer owns the plane state

The kernel's rule (Linux v7.3 `drm_atomic_set_property`, drivers without
`atomic_async_check` such as nvidia-drm 620): in an async commit every
property must keep its current value, except `FB_ID`, `IN_FENCE_FD` and
`FB_DAMAGE_CLIPS` of the primary plane. -/

inductive Key where
  | fb | fence | damage | other (n : Nat)
  deriving DecidableEq

/-- May this key change in an async commit (on the primary plane)? -/
def flipKey : Key → Bool
  | .fb | .fence | .damage => true
  | .other _ => false

/-- KMS state: plane → property → value. -/
abbrev KState := Nat → Key → Nat

structure Entry where
  plane : Nat
  key : Key
  val : Nat

/-- The primary plane. -/
def primary : Nat := 0

/-- The kernel accepts the async request `req` against state `K`. -/
def asyncOk (K : KState) (req : List Entry) : Prop :=
  ∀ e ∈ req, e.val = K e.plane e.key ∨ (e.plane = primary ∧ flipKey e.key = true)

/-- A frame's request as Smithay builds it: every property of every plane
it includes, from the frame's configuration `cfg`. -/
def frameRequest (planes : List Nat) (keys : List Key) (cfg : KState) : List Entry :=
  planes.flatMap fun p => keys.map fun k => ⟨p, k, cfg p k⟩

/-- #1948's conditions, read against the writer's model `M`: every other
plane is unchanged (`skip`) and the primary plane is compatible (only its
buffer, fence and damage differ). If the model is the kernel's state, the
async request is legal. -/
theorem async_request_legal (K M cfg : KState) (planes : List Nat) (keys : List Key)
    (coherent : M = K)
    (others_skip : ∀ p ∈ planes, p ≠ primary → ∀ k, cfg p k = M p k)
    (primary_compatible : ∀ k, flipKey k = false → cfg primary k = M primary k) :
    asyncOk K (frameRequest planes keys cfg) := by
  subst coherent
  intro e he
  simp only [frameRequest, List.mem_flatMap, List.mem_map] at he
  obtain ⟨p, hp, k, _, rfl⟩ := he
  by_cases hpp : p = primary
  · by_cases hk : flipKey k = true
    · exact Or.inr ⟨hpp, hk⟩
    · left
      have := primary_compatible k (by simpa using hk)
      subst hpp
      exact this
  · exact Or.inl (others_skip p hp hpp k)

/-- Boundary: a cursor-plane change (another plane's `FB_ID` or position)
in the request makes the kernel refuse it. -/
theorem cursor_change_rejected (K : KState) (req : List Entry) (e : Entry)
    (he : e ∈ req) (hp : e.plane ≠ primary) (hv : e.val ≠ K e.plane e.key) :
    ¬ asyncOk K req := by
  intro h
  rcases h e he with h1 | ⟨h2, _⟩
  · exact hv h1
  · exact hp h2

/-- Applying a committed request to a state. -/
def apply (req : List Entry) (S : KState) : KState :=
  req.foldl (fun S e => fun p k => if p = e.plane ∧ k = e.key then e.val else S p k) S

/-- One writer: each commit either succeeds (kernel and model both apply
it) or fails (neither changes). The model stays the kernel's state. -/
def run : List (List Entry × Bool) → KState → KState
  | [], S => S
  | (req, ok) :: rest, S => run rest (if ok then apply req S else S)

theorem single_writer_coherent (K M : KState) (events : List (List Entry × Bool))
    (h : M = K) : run events M = run events K := by
  subst h; rfl

/-- Two writers: a commit by the second writer changes the kernel's state
but not the first writer's model, which is then wrong. -/
theorem second_writer_breaks_model :
    ∃ (K : KState) (req : List Entry), apply req K ≠ K := by
  refine ⟨fun _ _ => 0, [⟨primary, .fb, 1⟩], ?_⟩
  intro h
  have := congrFun (congrFun h primary) Key.fb
  simp [apply, primary] at this

/-! ## T5. Remembering a rejected async flip

A driver may refuse async flips for some primary configurations (on
Intel, some modifiers). Model: configurations are numbers, `bad c` says
the driver refuses `c` (deterministically). Per frame: a new
configuration clears the memo; an attempt is made unless the memo is
set; a refusal sets it (and the frame flips with vsync instead). -/

structure Memo where
  prev : Option Nat
  failed : Bool
  rejected : Nat
  runs : Nat

def Memo.step (bad : Nat → Bool) (m : Memo) (c : Nat) : Memo :=
  let newRun := decide (m.prev ≠ some c)
  let f0 := if newRun then false else m.failed
  let r := !f0 && bad c
  { prev := some c
    failed := f0 || r
    rejected := m.rejected + (if r then 1 else 0)
    runs := m.runs + (if newRun then 1 else 0) }

def Memo.start : Memo := ⟨none, false, 0, 0⟩

def Memo.inv (bad : Nat → Bool) (m : Memo) : Prop :=
  (m.prev = none ∧ m.rejected = 0 ∧ m.failed = false ∧ m.runs = 0) ∨
  (m.prev ≠ none ∧ m.rejected + (if m.failed then 0 else 1) ≤ m.runs ∧
    (m.failed = true → ∃ p, m.prev = some p ∧ bad p = true))

theorem Memo.inv_step (bad : Nat → Bool) (m : Memo) (c : Nat) (h : m.inv bad) :
    (m.step bad c).inv bad := by
  right
  unfold Memo.step
  rcases h with ⟨hp, hr, hf, hu⟩ | ⟨hp, hle, hbad⟩
  · simp [hp, hr, hu]
    cases hb : bad c <;> simp
  · refine ⟨by simp, ?_, ?_⟩
    · by_cases hn : m.prev = some c
      · simp only [hn, ne_eq, not_true_eq_false, decide_false, Bool.false_eq_true,
          ite_false]
        cases hfl : m.failed <;> cases hb : bad c <;> simp_all <;> omega
      · simp only [hn, ne_eq, not_false_eq_true, decide_true, ite_true]
        cases hfl : m.failed <;> cases hb : bad c <;> simp_all <;> omega
    · intro hfail
      by_cases hn : m.prev = some c
      · simp only [hn, ne_eq, not_true_eq_false, decide_false, Bool.false_eq_true,
          ite_false] at hfail ⊢
        cases hfl : m.failed
        · cases hb : bad c
          · simp_all
          · exact ⟨c, rfl, hb⟩
        · obtain ⟨p, hp', hbp⟩ := hbad hfl
          exact ⟨p, hn.symm.trans hp', hbp⟩
      · simp only [hn, ne_eq, not_false_eq_true, decide_true, ite_true] at hfail ⊢
        cases hb : bad c
        · simp_all
        · exact ⟨c, rfl, hb⟩

def Memo.runAll (bad : Nat → Bool) : List Nat → Memo → Memo
  | [], m => m
  | c :: cs, m => Memo.runAll bad cs (m.step bad c)

theorem Memo.inv_runAll (bad : Nat → Bool) (cs : List Nat) (m : Memo) (h : m.inv bad) :
    (Memo.runAll bad cs m).inv bad := by
  induction cs generalizing m with
  | nil => exact h
  | cons c rest ih => exact ih _ (Memo.inv_step bad m c h)

/-- At most one refused async ioctl per run of equal primary
configurations (retrying every frame would cost one per frame). -/
theorem memo_one_rejection_per_run (bad : Nat → Bool) (cs : List Nat) :
    (Memo.runAll bad cs Memo.start).rejected ≤ (Memo.runAll bad cs Memo.start).runs := by
  have h := Memo.inv_runAll bad cs Memo.start (Or.inl ⟨rfl, rfl, rfl, rfl⟩)
  rcases h with ⟨_, hr, _, _⟩ | ⟨_, hle, _⟩
  · omega
  · split at hle <;> omega

/-- And the memo only ever skips a configuration the driver refuses: no
tearing frame is lost to it. -/
theorem memo_skips_only_bad (bad : Nat → Bool) (m : Memo) (c : Nat) (h : m.inv bad)
    (same : m.prev = some c) (skipped : m.failed = true) : bad c = true := by
  rcases h with ⟨hp, _⟩ | ⟨_, _, hbad⟩
  · rw [hp] at same; cases same
  · obtain ⟨p, hp, hb⟩ := hbad skipped
    rw [hp] at same
    cases same
    exact hb

/-! ## T6. Tearing under VRR

Model of a VRR panel: the scan of a frame flipped at `f` (while the panel
waits in blanking) runs over `[f, f + A)`; afterwards the panel waits in
blanking up to `W` for the next flip, then repeats the old frame. An
async flip tears exactly when it lands inside a scan. Flips spaced `F`
apart with `A ≤ F ≤ A + W` all land in blanking. -/

/-- The flip at `f + F` lands in the blanking window after the scan of the
frame flipped at `f`. -/
theorem vrr_no_tear (f A W F : Nat) (h1 : A ≤ F) (h2 : F ≤ A + W) :
    f + A ≤ f + F ∧ f + F ≤ f + A + W := by omega

/-- Every frame of a steady sequence `f k = f 0 + k·F` lands in blanking,
so none tears: tearing under VRR only above the panel's maximum rate. -/
theorem vrr_sequence_no_tear (f0 A W F : Nat) (h1 : A ≤ F) (h2 : F ≤ A + W) :
    ∀ k, (f0 + k * F) + A ≤ f0 + (k + 1) * F ∧ f0 + (k + 1) * F ≤ (f0 + k * F) + A + W := by
  intro k
  rw [Nat.succ_mul]
  omega

/-- Boundary: faster than the scan (`F < A`, above 240 Hz here) the next
flip lands inside the scan, and an async flip tears. -/
theorem vrr_tear_boundary (f A F : Nat) (h : F < A) : f + F < f + A := by omega

/-- Boundary: slower than the panel's longest blanking (`F > A + W`,
below 48 Hz here) the flip lands after the repeat scan began, so it can
tear too (the driver's low-framerate compensation is outside this model). -/
theorem vrr_slow_boundary (f A W F : Nat) (h : A + W < F) : f + A + W < f + F := by omega

end Tearing
