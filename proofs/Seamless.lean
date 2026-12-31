/-!
# The user's software, seamless under Caelum

Kernel-checked with core Lean 4 (`lean`, no Mathlib).
X11 activation requests carry 32-bit millisecond timestamps from the X
server's `CLOCK_MONOTONIC` clock, which wraps every 2^32 ms (49.7 days).
Caelum compares them with the user's last key or button press as KWin's
`NET::timestampCompare` does (`xwayland.rs`, `not_older`):

    a == b || a.wrapping_sub(b) < 0x7fff_ffff

* P1 `not_older_iff`: on wrapped values, the comparison says "not older"
  exactly when the true time is not older, as long as the two true times
  are less than 2^31 - 1 ms (24.8 days) apart, in either direction.
* P1b `boundary`: past that distance it can be wrong: a timestamp
  2^31 + 2 ms *before* the press reads as newer. The bound in P1 is where
  the comparison fails, not a proof artefact.
* P2 `tool_activates`, `stale_app_waits`: `x11_activation` (the decision)
  always activates for a pager or tool (wmctrl sends source 0, xdotool 2),
  and never hands focus to another application whose timestamp is older
  than the user's last press (within P1's distance): the window demands
  attention instead. That is the focus-stealing guarantee.
-/
namespace Seamless

/-- 2^32 -/
def M : Nat := 4294967296
/-- 0x7fff_ffff = 2^31 - 1 -/
def H : Nat := 2147483647

/-- `u32::wrapping_sub` on values below 2^32. -/
def wsub (a b : Nat) : Nat := (a + M - b) % M

/-- Caelum's `not_older(a, b)`. -/
def notOlder (a b : Nat) : Bool := a == b || decide (wsub a b < H)

theorem not_older_iff (ta tb : Nat)
    (near : (tb ≤ ta → ta - tb < H) ∧ (ta < tb → tb - ta < H)) :
    notOlder (ta % M) (tb % M) = true ↔ tb ≤ ta := by
  unfold notOlder wsub M H at *
  simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq]
  omega

theorem boundary :
    let ta := 0; let tb := H + 3
    ta < tb ∧ notOlder (ta % M) (tb % M) = true := by
  decide

/-! ## P2: the decision -/

inductive Grant where
  | activate | attention | nothing
  deriving DecidableEq, Repr

/-- `x11_activation` in `crates/caelum-comp/src/xwayland.rs`. -/
def x11Activation (source : Nat) (alreadyActive someoneActive sameApp : Bool)
    (timestamp : Nat) (lastPress : Option Nat) : Grant :=
  if source ≠ 1 then .activate
  else if alreadyActive then .nothing
  else
    let fresh := match lastPress with
      | none => true
      | some p => notOlder timestamp p
    if !someoneActive || sameApp || timestamp == 0 || fresh then .activate
    else .attention

theorem tool_activates (s : Nat) (h : s ≠ 1) (a b c : Bool) (t : Nat) (p : Option Nat) :
    x11Activation s a b c t p = .activate := by
  simp [x11Activation, h]

/-- Another application's window (not active, not the active window's
process) asks with a nonzero timestamp `ts` older than the press `tp`
(true times less than 2^31 - 1 ms apart): it only gets attention. -/
theorem stale_app_waits (ts tp : Nat) (older : ts < tp) (near : tp - ts < H)
    (nonzero : ts % M ≠ 0) :
    x11Activation 1 false true false (ts % M) (some (tp % M)) = .attention := by
  have h : notOlder (ts % M) (tp % M) = false := by
    have := not_older_iff ts tp ⟨fun h => absurd h (by omega), fun _ => near⟩
    cases e : notOlder (ts % M) (tp % M)
    · rfl
    · exact absurd (this.mp e) (by omega)
  simp [x11Activation, h, nonzero]

end Seamless
