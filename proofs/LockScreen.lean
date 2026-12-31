/-
  The lock screen looks like Plasma's.

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/LockScreen.lean

  LS1  Plasma's background blur at the radius the greeter uses (50) draws on
       pyramid levels 3..6 only.
  LS2  The packed two-channel crossfade (two 8-bit channels per 32-bit lane
       pair) never carries between channels and stays between its ends.
  LS3  The blur pyramid halves exactly on a 32-aligned base, and all of its
       levels below the base cost less than a third of the base.
  LS4  At most one output shows the unlock prompt.
  LS5  The keyframe crossfade shows each keyframe exactly at its own factor,
       so the rest states (factor 0 and 1) are the exact precomputed images.
  LS6  Plasma's grace period (`LockGrace`) under Caelum: only the first lock
       screen of an idle lock has one; a lock request, sleep or a restart
       after a crash needs the password; the first motion on a surface never
       unlocks; and a grace counted on the boot clock never survives a
       sleep, where one counted on a clock that stops in suspend does.
       The session's end of it holds whenever it arrives, before the lock
       holds too, where an earlier version lost it. (Notebook section 6.)
-/

namespace LockScreen

/-! ## LS1: which FastBlur levels the greeter's blur uses

Qt5Compat `FastBlur.qml`: `lod = sqrt(radius / 64) * 1.2 - 0.2`; level `k`
(1..6) has centre `0.1 + 0.2 (k - 1)` and weight `1 - 2 |lod - centre|`
when that distance is below 0.5, else 0 (then normalised). The greeter's
`WallpaperFader` blurs with radius `50 * factor`; at rest (UI shown) the
radius is 50.

Everything is scaled by 10^6. `s6` is `sqrt(50/64)` in millionths:
`883883^2 <= 781250 * 10^6 < 883884^2`. -/

theorem sqrt_bracket :
    883883 * 883883 ≤ 781250 * 1000000 ∧ 781250 * 1000000 < 883884 * 883884 := by
  decide

/-- `lod` in millionths from `s6` (millionths of the square root),
rounded down: `1.2 * s6 - 200000`. -/
def lod6 (s6 : Nat) : Nat := 12 * s6 / 10 - 200000

theorem lod_bracket (s6 : Nat) (h1 : 883883 ≤ s6) (h2 : s6 ≤ 883884) :
    860659 ≤ lod6 s6 ∧ lod6 s6 ≤ 860660 := by
  unfold lod6; omega

/-- Distance on naturals. -/
def dist (a b : Nat) : Nat := if a ≥ b then a - b else b - a

/-- Centre of level `k` (1-based), in millionths. -/
def centre (k : Nat) : Nat := 100000 + 200000 * (k - 1)

/-- Unnormalised weight of level `k` (millionths): `1 - 2 d` for `d < 1/2`. -/
def weight6 (lod : Nat) (k : Nat) : Nat :=
  if dist lod (centre k) < 500000 then 1000000 - 2 * dist lod (centre k) else 0

/-- At radius 50 levels 1 and 2 weigh nothing and levels 3..6 all weigh
something: the static blurred background is a blend of levels 3..6. -/
theorem radius50_levels (lod : Nat) (h1 : 860659 ≤ lod) (h2 : lod ≤ 860660) :
    weight6 lod 1 = 0 ∧ weight6 lod 2 = 0 ∧
    0 < weight6 lod 3 ∧ 0 < weight6 lod 4 ∧ 0 < weight6 lod 5 ∧ 0 < weight6 lod 6 := by
  unfold weight6 dist centre
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩ <;> split <;> split <;> omega

/-- The six weights at radius 50 sum to a positive number, so the
normalisation in `calculateWeights` divides by a positive sum. -/
theorem radius50_sum_pos (lod : Nat) (h1 : 860659 ≤ lod) (h2 : lod ≤ 860660) :
    0 < weight6 lod 1 + weight6 lod 2 + weight6 lod 3 + weight6 lod 4 +
      weight6 lod 5 + weight6 lod 6 := by
  have := (radius50_levels lod h1 h2).2.2.2.2.1
  omega

/-! ## LS2: the packed two-channel crossfade

Pixels are `0xAARRGGBB`. Masking with `0x00ff00ff` leaves two channels
`c0 + 2^16 c1` (each at most 255). With `t <= 256`,
`x (256 - t) + y t` per lane is at most `255 * 256 < 2^16`, so the two
lanes never carry into each other and `>> 8` returns each channel's blend. -/

theorem lane_fits (a b t : Nat) (ha : a ≤ 255) (hb : b ≤ 255) (ht : t ≤ 256) :
    a * (256 - t) + b * t ≤ 65280 := by
  have h1 : a * (256 - t) ≤ 255 * (256 - t) := Nat.mul_le_mul_right _ ha
  have h2 : b * t ≤ 255 * t := Nat.mul_le_mul_right _ hb
  have h3 : 255 * (256 - t) + 255 * t = 255 * 256 := by
    rw [← Nat.mul_add]; congr 1; omega
  omega

/-- The packed product splits into the two lane results with no carry. -/
theorem packed_lanes (a0 a1 b0 b1 t : Nat)
    (ha0 : a0 ≤ 255) (ha1 : a1 ≤ 255) (hb0 : b0 ≤ 255) (hb1 : b1 ≤ 255) (ht : t ≤ 256) :
    let l0 := a0 * (256 - t) + b0 * t
    let l1 := a1 * (256 - t) + b1 * t
    (a0 + 65536 * a1) * (256 - t) + (b0 + 65536 * b1) * t = l0 + 65536 * l1 ∧
      l0 < 65536 ∧ l1 < 65536 := by
  intro l0 l1
  have f0 := lane_fits a0 b0 t ha0 hb0 ht
  have f1 := lane_fits a1 b1 t ha1 hb1 ht
  refine ⟨?_, by omega, by omega⟩
  simp only [l0, l1, Nat.add_mul, Nat.mul_assoc, Nat.mul_comm 65536]
  omega

/-- Each blended channel stays between its two ends (no overshoot, so no
clamping is needed). -/
theorem blend_between (a b t : Nat) (ht : t ≤ 256) :
    min a b ≤ (a * (256 - t) + b * t) / 256 ∧ (a * (256 - t) + b * t) / 256 ≤ max a b := by
  have lo : min a b * 256 ≤ a * (256 - t) + b * t := by
    have e : min a b * 256 = min a b * (256 - t) + min a b * t := by
      rw [← Nat.mul_add]; congr 1; omega
    have h1 : min a b * (256 - t) ≤ a * (256 - t) := Nat.mul_le_mul_right _ (Nat.min_le_left a b)
    have h2 : min a b * t ≤ b * t := Nat.mul_le_mul_right _ (Nat.min_le_right a b)
    omega
  have hi : a * (256 - t) + b * t ≤ max a b * 256 := by
    have e : max a b * 256 = max a b * (256 - t) + max a b * t := by
      rw [← Nat.mul_add]; congr 1; omega
    have h1 : a * (256 - t) ≤ max a b * (256 - t) := Nat.mul_le_mul_right _ (Nat.le_max_left a b)
    have h2 : b * t ≤ max a b * t := Nat.mul_le_mul_right _ (Nat.le_max_right a b)
    omega
  constructor
  · exact (Nat.le_div_iff_mul_le (by decide)).mpr lo
  · exact Nat.lt_succ_iff.mp ((Nat.div_lt_iff_lt_mul (by decide)).mpr (by omega))

/-! ## LS3: the pyramid

`FastBlur` renders the source into a texture rounded up to multiples of 32
(`level1`), then halves five times (levels 2..6). On a base of `32 m`
every halving is exact, and the five lower levels hold fewer than a third
of the base's pixels. -/

theorem halvings_exact (m k : Nat) (hk : k ≤ 5) : 2 ^ k ∣ 32 * m := by
  have : 2 ^ k ∣ 2 ^ 5 := Nat.pow_dvd_pow 2 hk
  exact Nat.dvd_trans this (Nat.dvd_mul_right _ m)

/-- Pixels of levels 2..6 relative to level 1, in units of `4^-5`:
`4^4 + 4^3 + 4^2 + 4 + 1 = 341`, and `3 * 341 < 4^5`. -/
theorem pyramid_under_a_third : 3 * (256 + 64 + 16 + 4 + 1) < 1024 := by decide

/-! ## LS4: one prompt

The locker keeps one `active` output and one `ui_visible` flag; an output
shows the prompt when the flag is set and it is the active one. -/

structure Ui (Out : Type) where
  active : Option Out
  visible : Bool

def shows {Out : Type} (u : Ui Out) (o : Out) : Prop := u.visible = true ∧ u.active = some o

theorem one_prompt {Out : Type} (u : Ui Out) (o1 o2 : Out)
    (h1 : shows u o1) (h2 : shows u o2) : o1 = o2 := by
  have := h1.2.symm.trans h2.2
  exact Option.some.inj this

/-! ## LS5: rest states are exact

Keyframes `K_0 .. K_n` (`n >= 1`) sit at factors `j / n`. With the factor
`f` in units of `1/(256 n)` (so keyframe `j` is at `256 j`), the shown
frame blends `K_j` and `K_(j+1)` with `j = min (f / 256) (n - 1)` and
`t = f - 256 j`. At a keyframe's own factor the blend weight is 0 or 256,
so the frame is that keyframe exactly. -/

def segment (n f : Nat) : Nat := min (f / 256) (n - 1)
def within (n f : Nat) : Nat := f - 256 * segment n f

/-- Below the last keyframe: `t = 0`, the frame is `K_j` itself. -/
theorem exact_at_keyframe (n j : Nat) (hj : j < n) :
    segment n (256 * j) = j ∧ within n (256 * j) = 0 := by
  unfold within segment
  have : 256 * j / 256 = j := by omega
  rw [this]
  constructor <;> omega

/-- At the last keyframe (`f = 256 n`): segment `n - 1` with `t = 256`, so
the frame is `K_n` itself. -/
theorem exact_at_last (n : Nat) (hn : 1 ≤ n) :
    segment n (256 * n) = n - 1 ∧ within n (256 * n) = 256 := by
  unfold within segment
  have : 256 * n / 256 = n := by omega
  rw [this]
  constructor <;> omega

/-- In between, the blend weight is a valid crossfade weight (`t <= 256`). -/
theorem within_le (n f : Nat) (hn : 1 ≤ n) (hf : f ≤ 256 * n) : within n f ≤ 256 := by
  unfold within segment
  omega

/-! ## LS6: the grace period

`KSldApp` (kscreenlocker 6.8.4): the idle timeout locks `Delayed`, with a
grace of `LockGrace` seconds during which `userActivity` (any key, button,
wheel or pointer motion KWin sees) unlocks; the shortcut, logind's Lock and
lock-before-sleep lock `Immediate`, and a lock request while locked ends
the grace (`endGraceTime`).

Caelum: the compositor says `LOCK idle` for the idle policy and `LOCK`
otherwise; the session gives only the first lock screen of an idle lock
`CAELUM_LOCK_GRACE_MS`, and sends SIGUSR2 on logind's Lock and on
PrepareForSleep; the lock screen ends the grace at `lock time + grace` on
`CLOCK_BOOTTIME`. -/

inductive Origin | idle | request | sleep
  deriving DecidableEq

/-- The grace end the lock screen gets (boot-clock milliseconds), from
`spawn_locker`: an idle lock, the first lock screen of it, a positive
`lock_grace_seconds`. `t` is when it locks. -/
def graceEnd (o : Origin) (first : Bool) (g t : Nat) : Option Nat :=
  if o = .idle ∧ first = true ∧ 0 < g then some (t + g) else none

/-- An input unlocks without the password (`grace_unlock`): it counts (not
the first motion on a surface), the grace was not ended, and it comes
before the grace's end on the lock screen's clock. -/
def free (e : Option Nat) (ended counted : Bool) (now : Nat) : Prop :=
  counted = true ∧ ended = false ∧ ∃ x, e = some x ∧ now < x

theorem request_needs_password (first : Bool) (g t now : Nat) (c en : Bool) :
    ¬ free (graceEnd .request first g t) en c now := by
  simp [free, graceEnd]

theorem sleep_lock_needs_password (first : Bool) (g t now : Nat) (c en : Bool) :
    ¬ free (graceEnd .sleep first g t) en c now := by
  simp [free, graceEnd]

/-- A lock screen started again after a crash (`first = false`). -/
theorem restart_needs_password (o : Origin) (g t now : Nat) (c en : Bool) :
    ¬ free (graceEnd o false g t) en c now := by
  simp [free, graceEnd]

/-- SIGUSR2 (a lock request or sleep during the grace). -/
theorem ended_needs_password (e : Option Nat) (c : Bool) (now : Nat) :
    ¬ free e true c now := by
  simp [free]

/-- The first motion on a surface (`seen_move` still false). -/
theorem first_motion_never_unlocks (e : Option Nat) (en : Bool) (now : Nat) :
    ¬ free e en false now := by
  simp [free]

/-- And within the grace, a counted input does unlock. -/
theorem idle_grace_unlocks (g t d : Nat) (hg : 0 < g) (hd : d < g) :
    free (graceEnd .idle true g t) false true (t + d) := by
  simp [free, graceEnd, hg]
  omega

/-- The boot clock advances by a sleep's length `s`. Should SIGUSR2 not be
read before the machine freezes, an input `d` after the lock with a sleep
of at least the grace in between still needs the password. -/
theorem boot_clock_grace_never_survives_sleep (g t d s : Nat) (c : Bool)
    (hs : g ≤ s) : ¬ free (graceEnd .idle true g t) false c (t + d + s) := by
  simp only [free, graceEnd]
  split <;> simp <;> omega

/-- A clock that stops in suspend (`Instant`, `CLOCK_MONOTONIC`) adds
nothing for the sleep: an input right after waking from any sleep would
unlock, which is why the lock screen counts on the boot clock. -/
theorem stopping_clock_grace_survives_sleep (s : Nat) :
    let paused := 0 * s
    free (graceEnd .idle true 5000 0) false true (1000 + paused) := by
  simp [free, graceEnd]

/-! The order of the session's end and the lock holding (`ui::Grace`):
SIGUSR2 can arrive before the compositor confirms the lock (logind's Lock
or a sleep right after an idle lock). -/

inductive GState | offered (g : Nat) | running (untilT : Nat) | off
  deriving DecidableEq

inductive GEv | start (now : Nat) | stop

/-- `Grace::start` and `Grace::end`. -/
def step : GState → GEv → GState
  | .offered g, .start n => .running (n + g)
  | s, .start _ => s
  | _, .stop => .off

def gfree : GState → Nat → Bool
  | .running u, now => decide (now < u)
  | _, _ => false

theorem run_off (es : List GEv) : es.foldl step .off = .off := by
  induction es with
  | nil => rfl
  | cons e es ih => cases e <;> simpa [List.foldl, step] using ih

/-- After the session's end, whenever it came, no input unlocks. -/
theorem stop_is_final (s : GState) (es1 es2 : List GEv) (now : Nat) :
    gfree ((es1 ++ GEv.stop :: es2).foldl step s) now = false := by
  rw [List.foldl_append]
  simp only [List.foldl]
  have : step (es1.foldl step s) .stop = .off := by
    cases es1.foldl step s <;> rfl
  rw [this, run_off]
  rfl

/-- It starts once: a second lock (`Locked` again) does not renew it. -/
theorem starts_once (g a b : Nat) :
    [GEv.start a, GEv.start b].foldl step (.offered g) = .running (a + g) := rfl

/-- The earlier version kept only the end time and set it from the offer
on `Locked`, so an end before the lock held was lost. -/
def oldStep (g : Nat) : Option Nat → GEv → Option Nat
  | _, .start n => some (n + g)
  | _, .stop => none

theorem old_lost_an_early_stop :
    [GEv.stop, GEv.start 0].foldl (oldStep 5000) none = some 5000 ∧ 1000 < 5000 := by
  decide

end LockScreen

#print axioms LockScreen.radius50_levels
#print axioms LockScreen.radius50_sum_pos
#print axioms LockScreen.packed_lanes
#print axioms LockScreen.blend_between
#print axioms LockScreen.halvings_exact
#print axioms LockScreen.one_prompt
#print axioms LockScreen.exact_at_keyframe
#print axioms LockScreen.exact_at_last
#print axioms LockScreen.within_le
#print axioms LockScreen.request_needs_password
#print axioms LockScreen.sleep_lock_needs_password
#print axioms LockScreen.restart_needs_password
#print axioms LockScreen.ended_needs_password
#print axioms LockScreen.first_motion_never_unlocks
#print axioms LockScreen.idle_grace_unlocks
#print axioms LockScreen.boot_clock_grace_never_survives_sleep
#print axioms LockScreen.stopping_clock_grace_survives_sleep
#print axioms LockScreen.stop_is_final
#print axioms LockScreen.starts_once
#print axioms LockScreen.old_lost_an_early_stop
