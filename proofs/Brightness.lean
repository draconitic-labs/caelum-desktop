/-
  Caelum: the brightness keys.

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/Brightness.lean

  Integer model of `crates/caelum-shell/src/shortcuts/brightness.rs`. As in
  Plasma (powerdevil's `KWinDisplayBrightness`), a display's level runs
  over 0 ..= 10000 and a key steps it with powerdevil's `BrightnessLogic`;
  the monitor gets VCP 0x10 = round(level · vmax / 10000). `rdiv a b` is
  Qt's `qRound`/`std::round` of the non-negative a / b (half away from
  zero), the Rust `round_div`.

  B1  powerdevil's "Small" keys (±1 %) are the ordinary step rule with 100
      steps, and the ordinary keys are the rule with 20 steps
      (`calculateSteps(10000)`), so `Action::Brightness* { step }` with
      steps = 100 / step runs both Plasma shortcuts exactly.
  B2  every press moves the level, stays in 0 ..= 10000, and changes the
      percentage the OSD shows unless it reaches the end of the range.
  B3  for the VG259QM (vmax 100) the VCP value is the OSD percentage; for
      any vmax ≤ 10000 reading VCP c and writing it back gives c, so a
      read never causes a write and no step is lost to rounding.
  B4  powerdevil's tracking error, kept as an exact integer, returns a
      display clipped at an end to its old level when the keys go back.
  B5  the writer re-checks after each write: whenever it is idle, the
      monitor holds the last level asked for.
-/

namespace Brightness

/-- `round_div` in the Rust code. -/
def rdiv (a b : Nat) : Nat := (2 * a + b) / (2 * b)

/-- The OSD's number for a level (powerdevil: `qRound(ratio * 100)`). -/
def percent (v : Nat) : Nat := rdiv (v * 100) 10000

/-- `BrightnessLogic::stepToValue` at max 10000 (min 0). -/
def stepToValue (steps k : Nat) : Nat := min (rdiv (k * 10000) steps) 10000

/-- `BrightnessLogic::increased` at max 10000 (`power::logic_step`, up). -/
def up (steps v : Nat) : Nat :=
  if v = 10000 then 10000 else
  let k := steps - (10000 - v - 1) * steps / 10000
  let k := if percent (stepToValue steps k) ≤ percent v then k + 1 else k
  stepToValue steps k

/-- `BrightnessLogic::decreased` at max 10000. `k - 1` saturates at 0
    where the C++ goes to -1; `stepToValue` clamps both to 0. -/
def down (steps v : Nat) : Nat :=
  if v = 0 then 0 else
  let k := (v - 1) * steps / 10000
  let k := if percent (stepToValue steps k) ≥ percent v then k - 1 else k
  stepToValue steps k

/-- `BrightnessLogic::increasedSmall` at max 10000. -/
def upSmall (v : Nat) : Nat := min (rdiv (10000 * (percent v + 1)) 100) 10000

/-- `BrightnessLogic::decreasedSmall` at max 10000 (`p - 1` saturating is
    the C++ `max(valueMin, round(-100))` = 0). -/
def downSmall (v : Nat) : Nat := rdiv (10000 * (percent v - 1)) 100

/-! ## B1. One rule for both shortcuts -/

theorem small_up_is_grid (v : Nat) (h : v ≤ 10000) : upSmall v = up 100 v := by
  unfold up
  split
  · simp only [upSmall, percent, rdiv]; omega
  · dsimp only
    split
    all_goals (simp only [upSmall, stepToValue, percent, rdiv] at *; omega)

theorem small_down_is_grid (v : Nat) (h : v ≤ 10000) : downSmall v = down 100 v := by
  unfold down
  split
  · simp only [downSmall, percent, rdiv] at *; omega
  · dsimp only
    split
    all_goals (simp only [downSmall, stepToValue, percent, rdiv] at *; omega)

/-- `ScreenBrightnessLogic::calculateSteps`, the branches that decide 10000. -/
def calculateSteps (max : Nat) : Nat :=
  if max ≤ 20 then max
  else if max ≥ 100 ∨ max % 20 = 0 ∨ (max ≥ 80 ∧ max % 4 = 0) then 20
  else 0 -- (the 21 ..= 79 cases, not reached at 10000)

theorem normal_key_steps : calculateSteps 10000 = 100 / 5 := by decide

/-! ## B2. Each press moves, in range, and the OSD number changes -/

theorem up_moves (s v : Nat) (hs : s = 20 ∨ s = 100) (h : v < 10000) :
    v < up s v ∧ up s v ≤ 10000 ∧ (percent v < percent (up s v) ∨ up s v = 10000) := by
  unfold up
  split
  · omega
  · dsimp only
    split
    all_goals (rcases hs with rfl | rfl <;> simp only [stepToValue, percent, rdiv] at * <;> omega)

theorem down_moves (s v : Nat) (hs : s = 20 ∨ s = 100) (h : 0 < v) (hv : v ≤ 10000) :
    down s v < v ∧ (percent (down s v) < percent v ∨ down s v = 0) := by
  unfold down
  split
  · omega
  · dsimp only
    split
    all_goals (rcases hs with rfl | rfl <;> simp only [stepToValue, percent, rdiv] at * <;> omega)

theorem ends_stay (s : Nat) : up s 10000 = 10000 ∧ down s 0 = 0 := by
  constructor
  · unfold up; simp only [↓reduceIte]
  · unfold down; simp only [↓reduceIte]

/-! ## B3. Level ↔ VCP -/

/-- The VCP value written for a level (`vcp_of`). -/
def vcp (vmax r : Nat) : Nat := rdiv (r * vmax) 10000

/-- The level read from a VCP value (`level_of`). -/
def level (vmax c : Nat) : Nat := rdiv (c * 10000) vmax

theorem vg259qm_vcp_is_percent (r : Nat) : vcp 100 r = percent r := by
  simp only [vcp, percent]

theorem read_then_write_is_identity (vmax c : Nat) (h0 : 0 < vmax) (h1 : vmax ≤ 10000) :
    vcp vmax (level vmax c) = c := by
  unfold vcp level rdiv
  generalize hr : (2 * (c * 10000) + vmax) / (2 * vmax) = r
  have hd := Nat.div_add_mod (2 * (c * 10000) + vmax) (2 * vmax)
  have hm := Nat.mod_lt (2 * (c * 10000) + vmax) (show 2 * vmax > 0 by omega)
  rw [hr] at hd
  generalize (2 * (c * 10000) + vmax) % (2 * vmax) = m at hd hm
  have e1 : 2 * vmax * r = 2 * (r * vmax) := by
    rw [Nat.mul_assoc, Nat.mul_comm vmax r]
  rw [e1] at hd
  by_cases hv : vmax = 10000
  · have e2 : r * vmax = r * 10000 := by rw [hv]
    rw [hv] at hd hm; omega
  · generalize r * vmax = x at hd ⊢; omega

/-! ## B4. powerdevil's tracking error, in integers -/

def clamp (t : Int) : Int := max 0 (min t 10000)

/-- One display following a reference delta `d` (`adjustBrightnessRatio`):
    the new level and the new tracking error. -/
def follow (b e d : Int) : Int × Int := (clamp (b + d + e), b + d + e - clamp (b + d + e))

theorem back_and_forth (b d : Int) (hb : 0 ≤ b ∧ b ≤ 10000) :
    let s := follow b 0 d
    (follow s.1 s.2 (-d)).1 = b := by
  simp only [follow, clamp]; omega

/-! ## B5. The writer -/

/-- The writer's view of one display: `target` the VCP value asked for,
    `hw` what the monitor holds, `due` a write is scheduled. -/
structure W where
  target : Nat
  hw : Nat
  due : Bool

/-- A press sets a new target and schedules a write when it differs. -/
def press (w : W) (t : Nat) : W := { w with target := t, due := w.due || t != w.hw }

/-- A successful write of `sent` (the target copied before the I2C
    transfer); presses may have changed `target` meanwhile, so the writer
    schedules again when they differ. -/
def written (w : W) (sent : Nat) : W := { w with hw := sent, due := sent != w.target }

/-- A failed write keeps the write scheduled (retried after a back-off). -/
def failed (w : W) : W := { w with due := true }

def Inv (w : W) : Prop := w.due = false → w.hw = w.target

theorem press_keeps (w : W) (t : Nat) (h : Inv w) : Inv (press w t) := by
  unfold Inv press at *
  cases hd : w.due <;> simp_all

theorem written_keeps (w : W) (sent : Nat) : Inv (written w sent) := by
  unfold Inv written; simp

theorem failed_keeps (w : W) : Inv (failed w) := by
  unfold Inv failed; simp

end Brightness
