/-!
# IdleInhibit: D-Bus idle inhibition in caelum-comp

Lean 4 core only; check with
`lean proofs/IdleInhibit.lean`.

Time is in milliseconds (`Nat`). A *stage* is one step of the `[idle]`
policy (lock, screens off, suspend) with threshold `θ`; its *base* `b` is
the newest of the last input and the moment the stage was last *freed*
(went from blocked to not blocked). The timer fires at the earliest pending
`b + θ` (Protocols.lean P1–P3).

* II1 `close`: screen inhibitions imply sleep ones (powerdevil's
  `addInhibitionTypeHelper`).
* II2 `step`, `blocked_disarms`, `freed_moves_base`: a blocked stage has no
  deadline (zero wakeups however long the video), and counts from its
  freeing; a stage never fires early (`step_never_early`), and per base the
  firings are bounded by the stage count (`firings_le_stages`).
* II3 `bump_delays_lock`, `held_fires_lock`, `unrelated_change_keeps_deadline`,
  `plasma_restart_delays_off`: the alternatives lose. Counting any
  inhibition as activity when the timer fires (the Wayland idle-inhibit
  path) cannot express powerdevil's per-policy semantics: a sleep-only
  inhibition (`org.freedesktop.PowerManagement.Inhibit`) would keep the
  screen from locking. Restarting every count on any inhibition change
  (powerdevil's timer refresh) postpones the screens-off stage when an
  audio-only inhibition starts; a per-stage base does not.
* II4 `short_no_change`, `transients_keep_base`: with powerdevil's 5 s grace,
  inhibitions shorter than it change nothing, so a chat client that inhibits
  briefly every minute never postpones screen-off.
* II5 `leave_clears`, `leave_keeps_others`: an owner leaving the bus removes
  exactly its inhibitions.
* II6 `lock_flip_changes_iff_screen`: locking changes what is blocked exactly
  when a screen inhibition is active (powerdevil's `unavailablePolicies`),
  so only then does locking restart the counts.
* II7 `sync_mem`, `sync_settles`, `own_never_mirrored`: logind's blocking
  inhibitors are mirrored exactly, settle after one look, and never include
  the compositor's own (powerdevil's `checkLogindInhibitions`).
-/

namespace IdleInhibit

/-! ## II1: policies -/

/-- powerdevil's two policies: `ChangeScreenSettings` (4) and
`InterruptSession` (1). -/
structure Pol where
  screen : Bool
  sleep : Bool
deriving DecidableEq

/-- `addInhibitionTypeHelper`: a screen inhibition also blocks sleep. -/
def close (p : Pol) : Pol := { screen := p.screen, sleep := p.sleep || p.screen }

theorem close_screen_sleep (p : Pol) (h : p.screen = true) : (close p).sleep = true := by
  simp [close, h]

theorem close_idem (p : Pol) : close (close p) = close p := by
  cases p with
  | mk s l => cases s <;> cases l <;> rfl

/-! ## II2: held stages -/

/-- A stage's fate when the timer fires at `t`. -/
inductive Fate where
  | wait (d : Nat)
  | fire
  | hold
deriving DecidableEq

/-- Due stages fire unless blocked; blocked ones are held. -/
def step (b θ t : Nat) (blocked : Bool) : Fate :=
  if t < b + θ then .wait (b + θ) else if blocked then .hold else .fire

theorem step_never_early (b θ t : Nat) (bl : Bool) (h : step b θ t bl = .fire) :
    b + θ ≤ t := by
  unfold step at h
  by_cases ht : t < b + θ
  · simp [ht] at h
  · omega

theorem step_wait_future (b θ t d : Nat) (bl : Bool) (h : step b θ t bl = .wait d) :
    t < d := by
  unfold step at h
  by_cases ht : t < b + θ
  · simp [ht] at h; omega
  · by_cases hb : bl = true <;> simp [ht, hb] at h

theorem step_blocked_not_fire (b θ t : Nat) (h : step b θ t true = .fire) : False := by
  unfold step at h
  by_cases ht : t < b + θ <;> simp [ht] at h

/-- A stage's deadline: none once fired or while blocked. -/
def deadline (fired blocked : Bool) (b θ : Nat) : Option Nat :=
  if fired || blocked then none else some (b + θ)

/-- A blocked stage arms nothing: no wakeups while a video plays. -/
theorem blocked_disarms (fired : Bool) (b θ : Nat) : deadline fired true b θ = none := by
  simp [deadline]

/-- When a stage was last freed: moved to `t` exactly when it goes from
blocked to not blocked at `t`. -/
def freedAt (wasBlocked nowBlocked : Bool) (freed t : Nat) : Nat :=
  if wasBlocked && !nowBlocked then t else freed

/-- A stage's base: the newest of the last input and its freeing. -/
def sbase (input freed : Nat) : Nat := max input freed

/-- Freed at `t`, the stage counts from `t` at the earliest: a video that
ends after an hour without input does not blank the screen at once. -/
theorem freed_moves_base (input freed t θ : Nat) :
    deadline false false (sbase input (freedAt true false freed t)) θ =
      some (max input t + θ) := by
  simp [deadline, sbase, freedAt]

/-- A change that leaves a stage's blocked state alone keeps its deadline. -/
theorem unrelated_change_keeps_deadline (b : Bool) (input freed t θ : Nat) :
    deadline false b (sbase input (freedAt b b freed t)) θ =
      deadline false b (sbase input freed) θ := by
  cases b <;> simp [freedAt]

/-- Each firing within one base removes at least one stage from the
waiting set (`step` turns every due stage into `fire` or `hold`); a strictly
decreasing count of waiting stages bounds the firings by the stage count. -/
theorem firings_le_stages (w : Nat → Nat) (n : Nat)
    (hdec : ∀ k, k < n → w (k + 1) < w k) : w n + n ≤ w 0 := by
  induction n with
  | zero => simp
  | succ m ih =>
    have h1 := ih (fun k hk => hdec k (by omega))
    have h2 := hdec m (by omega)
    omega

/-! ## II3: per-stage holding against the global bump -/

/-- Which stages a summary blocks: lock by a screen inhibition (or a
`ScreenSaver.Inhibit` still in its grace), screens off by a screen
inhibition while unlocked, suspend by a sleep inhibition. -/
def blocksLock (screen ssPending : Bool) : Bool := screen || ssPending
def blocksOff (screen locked : Bool) : Bool := screen && !locked
def blocksSuspend (sleep : Bool) : Bool := sleep

/-- The global bump: any inhibition at fire time counts as activity, for
every stage. -/
def bump (b θ t : Nat) (anyInhibition : Bool) : Fate :=
  if anyInhibition then .wait (t + θ) else step b θ t false

/-- Chrome's audio-only wake lock (`PowerManagement.Inhibit`: sleep only),
lock after 300 s: the bump never locks while it lasts. -/
theorem bump_delays_lock : bump 0 300000 300000 true = .wait 600000 := by decide

/-- The held design locks on time: a sleep-only inhibition does not block
the lock stage. -/
theorem held_fires_lock :
    step 0 300000 300000 (blocksLock (close ⟨false, true⟩).screen false) = .fire := by
  decide

/-- …and still holds suspend. -/
theorem held_holds_suspend :
    step 0 7200000 7200000 (blocksSuspend (close ⟨false, true⟩).sleep) = .hold := by
  decide

/-- Screens off after 300 s; audio (sleep only) starts at 240 s and is
enforced 5 s later. Restarting every count there (powerdevil) blanks the
screens at 545 s; the per-stage base leaves them at 300 s. -/
theorem plasma_restart_delays_off :
    deadline false (blocksOff (close ⟨false, true⟩).screen false) (sbase 245000 0) 300000
        = some 545000 ∧
    deadline false (blocksOff (close ⟨false, true⟩).screen false)
        (sbase 0 (freedAt false false 0 245000)) 300000 = some 300000 := by
  decide

/-! ## II4: the 5 s grace -/

/-- Change instants an inhibition `[add, rel)` produces with grace `D`:
none if released within the grace; else its promotion and its release. -/
def changes (D add rel : Nat) : List Nat :=
  if rel < add + D then [] else [add + D, rel]

theorem short_no_change (D add rel : Nat) (h : rel < add + D) : changes D add rel = [] := by
  simp [changes, h]

/-- The base is the newest of the last input and every change instant. -/
def base (input : Nat) (cs : List Nat) : Nat := cs.foldl max input

/-- Inhibitions all shorter than the grace leave the base at the last input:
the stage fires at `input + θ` however often they come. -/
theorem transients_keep_base (D input : Nat) (xs : List (Nat × Nat))
    (h : ∀ x ∈ xs, x.2 < x.1 + D) :
    base input (xs.flatMap (fun x => changes D x.1 x.2)) = input := by
  have : xs.flatMap (fun x => changes D x.1 x.2) = [] := by
    induction xs with
    | nil => rfl
    | cons y ys ih =>
      simp only [List.flatMap_cons]
      rw [short_no_change D y.1 y.2 (h y (by simp))]
      exact ih (fun x hx => h x (by simp [hx]))
  simp [this, base]

/-- Without the grace every short inhibition moves the base: one every
minute keeps a ten-minute stage from ever being due. -/
theorem no_grace_moves_base (add rel : Nat) (h : add ≤ rel) :
    add ≤ base 0 (changes 0 add rel) := by
  have hc : changes 0 add rel = [add, rel] := by simp [changes]; omega
  rw [hc]
  simp [base]
  omega

/-! ## II5: an owner leaving -/

structure Entry where
  cookie : Nat
  owner : Nat
deriving DecidableEq

def leave (o : Nat) (es : List Entry) : List Entry := es.filter (fun e => e.owner != o)

theorem leave_clears (o : Nat) (es : List Entry) : ∀ e ∈ leave o es, e.owner ≠ o := by
  intro e he
  simp [leave, List.mem_filter] at he
  exact he.2

theorem leave_keeps_others (o : Nat) (es : List Entry) (e : Entry) (he : e ∈ es)
    (ho : e.owner ≠ o) : e ∈ leave o es := by
  simp [leave, List.mem_filter, he, ho]

/-! ## II6: locking and the counts -/

/-- powerdevil's `unavailablePolicies`: screen settings stop mattering while
the screen locker is active; sleep always matters. -/
def unavailable (screen sleep locked : Bool) : Bool × Bool :=
  (screen && !locked, sleep || screen)

theorem lock_flip_changes_iff_screen (screen sleep : Bool) :
    unavailable screen sleep false ≠ unavailable screen sleep true ↔ screen = true := by
  cases screen <;> cases sleep <;> decide

/-! ## II7: logind's blocking inhibitors, mirrored

powerdevil's `checkLogindInhibitions`, as `dbus.rs` `logind_diff` and
`sync_logind` do it. Each time logind's blocking set changes
(`BlockInhibited`), the listing is filtered to the blocking ones for idle or
sleep that are not the compositor's own (`wanted`). The ones not yet held
are added (`fresh`); the held ones no longer wanted are released (`gone`).
After one sync, the held set is exactly what is wanted, and a second look
changes nothing. So a stale logind entry never keeps a stage blocked, and a
repeated `PropertiesChanged` never adds a duplicate. -/

structure LInh where
  key : Nat
  blocking : Bool
  types : Nat
  pid : Nat
deriving DecidableEq

def wanted (me : Nat) (l : List LInh) : List LInh :=
  l.filter (fun i => i.blocking && i.types != 0 && i.pid != me)

def fresh (held w : List LInh) : List LInh := w.filter (fun i => decide (i ∉ held))
def gone (held w : List LInh) : List LInh := held.filter (fun h => decide (h ∉ w))
def sync (held w : List LInh) : List LInh := held.filter (fun h => decide (h ∈ w)) ++ fresh held w

theorem sync_mem (held w : List LInh) (x : LInh) : x ∈ sync held w ↔ x ∈ w := by
  by_cases h : x ∈ held <;> simp [sync, fresh, List.mem_filter, h]

theorem sync_settles (held w : List LInh) :
    fresh (sync held w) w = [] ∧ gone (sync held w) w = [] := by
  constructor
  · apply List.filter_eq_nil_iff.mpr
    intro x hx
    simp [(sync_mem held w x).mpr hx]
  · apply List.filter_eq_nil_iff.mpr
    intro x hx
    simp [(sync_mem held w x).mp hx]

theorem own_never_mirrored (me : Nat) (l : List LInh) : ∀ i ∈ wanted me l, i.pid ≠ me := by
  intro i hi
  simp [wanted, List.mem_filter] at hi
  exact hi.2.2

end IdleInhibit

#print axioms IdleInhibit.firings_le_stages
#print axioms IdleInhibit.transients_keep_base
#print axioms IdleInhibit.lock_flip_changes_iff_screen
#print axioms IdleInhibit.sync_mem
#print axioms IdleInhibit.sync_settles
#print axioms IdleInhibit.own_never_mirrored
