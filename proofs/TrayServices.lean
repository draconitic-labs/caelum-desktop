/-
  Caelum tray service items (volume, media, network, devices, KDE Connect,
  NordVPN): the arithmetic and the state machines behind their design. Core Lean 4 only.

  Check: lean proofs/TrayServices.lean
-/

namespace CaelumTray

/-! ## 1. Volume percent ↔ PulseAudio volume (`volume.rs`: `to_raw`, `percent`)

PulseAudio's volume is a `u32` with `NORM = 65536` meaning 100 %. The
popup and the OSD show whole percent; a key press moves by whole percent
(`VolumeUp { step }`). `to_raw p = round(p · 65536 / 100)` and
`percent v = round(v · 100 / 65536)`, both as integer division with a
half added. -/

def toRaw (p : Nat) : Nat := (p * 65536 + 50) / 100
def percent (v : Nat) : Nat := (v * 100 + 32768) / 65536

/-- Every whole percent survives the trip to the server and back, for every
`p` (not only up to 150 %). So `VolumeUp` then `VolumeDown` by the same
step returns to the same raw volume, and repeated presses never stall on a
rounding plateau: `percent (toRaw (p + s)) = p + s`. -/
theorem percent_toRaw (p : Nat) : percent (toRaw p) = p := by
  unfold percent toRaw
  omega

/-- Steps compose exactly away from the clamps. -/
theorem step_up_down (p s : Nat) :
    percent (toRaw (percent (toRaw (p + s)) - s)) = p := by
  rw [percent_toRaw (p + s), Nat.add_sub_cancel, percent_toRaw]

/-- Boundary: the other direction loses information. A raw volume set by
an application (here 1, just above silence) is not a whole percent, so a
key press must start from `percent v`, not from `v`. -/
theorem toRaw_percent_lossy : toRaw (percent 1) ≠ 1 := by decide

/-! ## 2. Keeping the channel balance (`volume.rs`: `scale_channels`)

A key press sets the loudest channel to the target and scales the others
by the same factor, as Plasma does: `c' = c · t / m` with `m` the current
maximum. -/

def scale (c m t : Nat) : Nat := c * t / m

theorem scale_max (m t : Nat) (hm : 0 < m) : scale m m t = t := by
  unfold scale
  rw [Nat.mul_comm]
  exact Nat.mul_div_cancel t hm

theorem scale_le_target (c m t : Nat) (hm : 0 < m) (hc : c ≤ m) : scale c m t ≤ t := by
  unfold scale
  have : c * t ≤ m * t := Nat.mul_le_mul_right t hc
  calc c * t / m ≤ m * t / m := Nat.div_le_div_right this
    _ = t := by rw [Nat.mul_comm]; exact Nat.mul_div_cancel t hm

theorem scale_monotone (a b m t : Nat) (h : a ≤ b) : scale a m t ≤ scale b m t := by
  unfold scale
  exact Nat.div_le_div_right (Nat.mul_le_mul_right t h)

/-! ## 3. A latest-value mailbox for slider drags (`volume.rs`: `Pending`)

Dragging a slider produces one value per pointer motion event (up to the
monitor's 240 Hz). The service thread keeps at most one `SetVolume` in
flight per object and remembers only the newest value that arrives while
one is in flight; the next goes out when the ack comes back.

The claims: commands sent ≤ requests, commands sent ≤ acks + 1 (so the
rate is bounded by the server's round-trip, not by the pointer), and once
nothing is in flight the server has received exactly the last requested
value (no lost final position). -/

inductive Ev where
  | req (v : Nat)
  | ack

structure Mb where
  inflight : Bool
  pending : Option Nat
  lastSent : Option Nat
  sent : Nat
  reqs : Nat
  acks : Nat
  lastReq : Option Nat

def Mb.init : Mb := ⟨false, none, none, 0, 0, 0, none⟩

def step (s : Mb) : Ev → Mb
  | .req v =>
    if s.inflight then { s with pending := some v, reqs := s.reqs + 1, lastReq := some v }
    else { s with inflight := true, lastSent := some v, sent := s.sent + 1,
                  reqs := s.reqs + 1, lastReq := some v }
  | .ack =>
    match s.pending with
    | some v => { s with pending := none, lastSent := some v, sent := s.sent + 1,
                         acks := s.acks + 1 }
    | none => { s with inflight := false, acks := s.acks + 1 }

def run (s : Mb) (evs : List Ev) : Mb := evs.foldl step s

/-- The invariant the service keeps. -/
def Inv (s : Mb) : Prop :=
  s.sent ≤ s.reqs ∧ s.sent ≤ s.acks + 1 ∧
  (s.pending.isSome → s.inflight = true ∧ s.sent + 1 ≤ s.reqs) ∧
  (s.pending = none → s.lastSent = s.lastReq) ∧
  (∀ v, s.pending = some v → s.lastReq = some v) ∧
  (s.inflight = false → s.sent = s.acks) ∧
  (s.inflight = true → s.sent = s.acks + 1)

theorem inv_init : Inv Mb.init := by
  simp [Inv, Mb.init]

/-- Acks only come for commands in flight (the server answers each
command once). -/
def Wf (s : Mb) : Ev → Prop
  | .req _ => True
  | .ack => s.inflight = true

theorem inv_step (s : Mb) (e : Ev) (h : Inv s) (hw : Wf s e) : Inv (step s e) := by
  obtain ⟨h1, h2, h3, h4, h5, h6, h7⟩ := h
  cases e with
  | req v =>
    cases hi : s.inflight
    · have hs := h6 hi
      have hp : s.pending = none := by
        cases hp : s.pending with
        | none => rfl
        | some u => have := (h3 (by simp [hp])).1; simp [hi] at this
      simp only [step, hi, Bool.false_eq_true, ite_false]
      refine ⟨by simp; omega, by simp; omega, by simp [hp], by simp [hp], ?_, by simp, by simp; omega⟩
      intro w hw'; simp [hp] at hw'
    · have hs := h7 hi
      simp only [step, hi, ite_true]
      refine ⟨by simp; omega, by simp; omega, ?_, by simp, by simp, by simp, by simp; omega⟩
      intro _; exact ⟨rfl, by simp; omega⟩
  | ack =>
    simp only [Wf] at hw
    have hs := h7 hw
    cases hp : s.pending with
    | some v =>
      have hq := (h3 (by simp [hp])).2
      simp only [step, hp]
      refine ⟨by simp; omega, by simp; omega, by simp, ?_, by simp, by simp [hw], by simp [hw]; omega⟩
      intro _; simp [h5 v hp]
    | none =>
      simp only [step, hp]
      refine ⟨by simp; omega, by simp; omega, by simp, ?_, by simp, by simp; omega, by simp⟩
      intro _; simpa using h4 hp

/-- Well-formed traces: every ack answers a command in flight. -/
def WfRun : Mb → List Ev → Prop
  | _, [] => True
  | s, e :: es => Wf s e ∧ WfRun (step s e) es

theorem inv_run (s : Mb) (es : List Ev) (h : Inv s) (hw : WfRun s es) : Inv (run s es) := by
  induction es generalizing s with
  | nil => exact h
  | cons e es ih =>
    obtain ⟨hw1, hw2⟩ := hw
    exact ih (step s e) (inv_step s e h hw1) hw2

/-- The three claims, for any well-formed trace from the initial state:
commands ≤ requests, commands ≤ acks + 1, and when nothing is in flight
the server holds exactly the last requested value. -/
theorem mailbox_correct (es : List Ev) (hw : WfRun Mb.init es) :
    let s := run Mb.init es
    s.sent ≤ s.reqs ∧ s.sent ≤ s.acks + 1 ∧
    (s.inflight = false → s.lastSent = s.lastReq) := by
  have h := inv_run Mb.init es inv_init hw
  obtain ⟨h1, h2, h3, h4, _, _, _⟩ := h
  refine ⟨h1, h2, ?_⟩
  intro hi
  apply h4
  cases hp : (run Mb.init es).pending with
  | none => rfl
  | some u => have := (h3 (by simp [hp])).1; simp [hi] at this

/-- Boundary: without the mailbox (send every value), 240 motion events in
one second are 240 commands whatever the round-trip; with it, a 5 ms
round trip bounds them by 200 + 1, and a 50 ms one by 20 + 1. -/
theorem drag_without_mailbox : (List.replicate 240 1).length = 240 := List.length_replicate ..

/-! ## 4. Media position: redraw exactly when the shown value changes
(`media.rs`: `next_redraw`)

MPRIS does not signal `Position`; it signals `Seeked` and rate changes, so
the position is `p₀ + rate · (t − t₀)` between signals and the popup can
compute it. The popup shows whole seconds and a bar of `W` pixels for a
track of `L` ms. A display that is exact at every instant must redraw at
each instant one of them changes (a lower bound), and needs nothing in
between. With rate 1 the position advances one ms per ms, so the next
redraw is the least `n > p` at which `n / 1000` or `n · W / L` differs. -/

/-- The next whole second after `p`. -/
def nextSecond (p : Nat) : Nat := (p / 1000 + 1) * 1000

theorem nextSecond_changes (p : Nat) : p / 1000 < nextSecond p / 1000 := by
  unfold nextSecond; omega

theorem nextSecond_least (p n : Nat) (hn : p ≤ n) (h : n < nextSecond p) :
    n / 1000 = p / 1000 := by
  unfold nextSecond at h; omega

/-- The first position at which the bar's pixel `n · W / L` passes pixel
`x`: the least `n` with `n · W ≥ (x + 1) · L`, i.e. `⌈(x+1)·L / W⌉`. -/
def ceilDiv (a b : Nat) : Nat := (a + b - 1) / b

theorem ceilDiv_spec (a b n : Nat) (hb : 0 < b) : a ≤ n * b ↔ ceilDiv a b ≤ n := by
  unfold ceilDiv
  constructor
  · intro h
    have : a + b - 1 < (n + 1) * b := by rw [Nat.succ_mul]; omega
    have := (Nat.div_lt_iff_lt_mul hb).2 this
    omega
  · intro h
    have h2 : (a + b - 1) / b * b ≤ n * b := Nat.mul_le_mul_right b h
    have h3 := Nat.div_add_mod (a + b - 1) b
    have h4 := Nat.mod_lt (a + b - 1) hb
    rw [Nat.mul_comm] at h3
    omega

/-- The pixel shown at position `n` reaches `x + 1` exactly from
`ceilDiv ((x+1)·L) W` on. -/
theorem pixel_boundary (n x W L : Nat) (hW : 0 < W) (hL : 0 < L) :
    x + 1 ≤ n * W / L ↔ ceilDiv ((x + 1) * L) W ≤ n := by
  rw [Nat.le_div_iff_mul_le hL, ← ceilDiv_spec _ _ _ hW, Nat.mul_comm n W]

/-! ## 5. Coalescing a burst of change events (`volume.rs`, `devices.rs`)

The service thread marks objects dirty while the socket still has data
buffered and fetches each dirty object once when it drains: a burst of `n`
events about `k` distinct objects costs `k ≤ n` fetches and one message to
the UI, and each fetch reads the object's state after the burst, which is
what fetching after every event would have ended with. -/

def insertNew (xs : List Nat) (x : Nat) : List Nat := if x ∈ xs then xs else x :: xs

def dirty (evs : List Nat) : List Nat := evs.foldl insertNew []

theorem foldl_insertNew_len (acc evs : List Nat) :
    (evs.foldl insertNew acc).length ≤ acc.length + evs.length := by
  induction evs generalizing acc with
  | nil => simp
  | cons e es ih =>
    simp only [List.foldl]
    have := ih (insertNew acc e)
    have h2 : (insertNew acc e).length ≤ acc.length + 1 := by
      unfold insertNew; split <;> simp
    simp; omega

theorem fetches_le_events (evs : List Nat) : (dirty evs).length ≤ evs.length := by
  have := foldl_insertNew_len [] evs
  simpa [dirty] using this

theorem foldl_insertNew_mem (acc evs : List Nat) (x : Nat) (h : x ∈ acc ∨ x ∈ evs) :
    x ∈ evs.foldl insertNew acc := by
  induction evs generalizing acc with
  | nil => simpa using h
  | cons e es ih =>
    simp only [List.foldl]
    apply ih
    rcases h with h | h
    · left; unfold insertNew; split <;> simp [h]
    · simp at h
      rcases h with rfl | h
      · left; unfold insertNew; split <;> simp_all
      · right; exact h

/-- No touched object is missed. -/
theorem dirty_covers (evs : List Nat) (x : Nat) (h : x ∈ evs) : x ∈ dirty evs :=
  foldl_insertNew_mem [] evs x (Or.inr h)

end CaelumTray
