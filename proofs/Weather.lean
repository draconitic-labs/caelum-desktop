/-
  Caelum weather widget: the arithmetic behind the fetch and
  wakeup schedule. Core Lean 4
  only (no Mathlib).

  Check: lean proofs/Weather.lean

  Times are whole seconds since the Unix epoch. Open-Meteo's `current` block
  is piecewise constant on slots of `p` seconds (`"interval": 900`, slot
  start = `current.time`), so the value a fetch at `f` returns is the value
  of slot `f / p` (for one model run).
-/

namespace CaelumWeather

/-! ## 1. Phase-aligned sampling of a slotted source

Candidate A (the Plasma original): one fetch every `p` seconds at an
arbitrary phase `φ` (whenever plasmashell started). Candidate B (Caelum):
one fetch every `p` seconds at phase `d`, a few seconds after each slot
boundary. Both make the same number of requests. Between two fetches the
widget shows the slot of the last fetch; it is stale exactly while the
true slot has moved on. -/

/-- A fetch at phase `d < p` inside period `k` reads slot `k`. -/
theorem slot_of_phase_fetch (p k d : Nat) (hd : d < p) : (k * p + d) / p = k := by
  have hp : 0 < p := by omega
  rw [Nat.add_comm, Nat.add_mul_div_right d k hp, Nat.div_eq_of_lt hd, Nat.zero_add]

/-- Between the fetch at `k p + d` and the next one at `(k+1) p + d`, the
shown slot `k` is the true slot `t / p` exactly while `t < (k+1) p`: the
stale stretch per period is `[(k+1) p, (k+1) p + d)`, of length `d`. -/
theorem shown_is_true_iff (p k d t : Nat) (hd : d < p)
    (h0 : k * p + d ≤ t) (_h1 : t < (k + 1) * p + d) :
    t / p = k ↔ t < (k + 1) * p := by
  have hp : 0 < p := by omega
  constructor
  · intro h
    have := Nat.lt_mul_div_succ t hp
    rw [h] at this
    rw [Nat.mul_comm]; exact this
  · intro h
    apply Nat.le_antisymm
    · have : t / p < k + 1 := (Nat.div_lt_iff_lt_mul hp).2 h
      omega
    · exact (Nat.le_div_iff_mul_le hp).2 (by omega)

/-- Boundary: with phase `d` the value is stale at `(k+1) p` (so phase 0
would be ideal) but a fetch exactly at the boundary races the server's
clock, which is why `d` is a small margin rather than 0. -/
theorem stale_just_after_boundary (p k d : Nat) (hd : 0 < d) (hdp : d < p) :
    ((k + 1) * p) / p ≠ k := by
  have hp : 0 < p := by omega
  rw [Nat.mul_div_cancel _ hp]; omega

/-- Every fetch of candidate B lands in its own slot, and every slot gets
one: no fetch is redundant (dropping fetch `k` leaves slot `k` unseen) and
none is missing. Same request rate as A, staleness `d` instead of `φ`. -/
theorem one_fetch_per_slot (p d j k : Nat) (hd : d < p) :
    (j * p + d) / p = (k * p + d) / p ↔ j = k := by
  rw [slot_of_phase_fetch p j d hd, slot_of_phase_fetch p k d hd]

/-! ## 2. Every notification instant lies on the fetch grid

UTC offsets in use are whole quarter hours, so local quarter-hour wall
times are UTC multiples of 900 s. The default notification times (08:00,
20:00), hourly forecast samples (rain/snow start and end), and alert
repeats of 30 min all coincide with fetch ticks: evaluating notifications
right after each fetch needs no timer of its own. -/

/-- A local wall time `day·86400 + h·3600 + 15j·60` with an offset that is
a multiple of 900 s is a multiple of 900 s in UTC. -/
theorem local_quarter_is_utc_quarter (day h j : Nat) (off : Int)
    (hoff : (900 : Int) ∣ off) :
    (900 : Int) ∣ ((day * 86400 + h * 3600 + 15 * j * 60 : Nat) : Int) - off := by
  omega

/-- Hourly samples sit on the 900 s grid. -/
theorem hour_on_quarter_grid (n : Nat) : 900 ∣ 3600 * n :=
  ⟨4 * n, by omega⟩

/-- An alert first shown at a fetch tick `900 m + d` and repeated every
`15 r` minutes is due again at a fetch tick. -/
theorem repeat_on_grid (m r d : Nat) : ∃ m', (900 * m + d) + 15 * r * 60 = 900 * m' + d :=
  ⟨m + r, by omega⟩

/-- Boundary: a repeat interval that is not a multiple of 15 min leaves the
grid (here 20 min), so the scheduler keeps a general `min(next due)` timer
for non-default settings instead of assuming the grid. -/
theorem repeat_off_grid : ¬ ∃ m', (900 * 0 + 2) + 20 * 60 = 900 * m' + 2 := by
  intro ⟨m', h⟩; omega

/-! ## 3. Countdown labels on wall-minute ticks

A window resetting at `R` shows `⌊(R − t)/60⌋` minutes. The original
re-evaluates every 30 s, so it shows the value at some `t₀ ∈ (t − 30, t]`.
Caelum evaluates at `t' = t − t mod 60`, the start of the current wall
minute, so every window's label changes only at minute boundaries: one
wakeup per minute for any number of windows, instead of two. -/

/-- Evaluating at an earlier time `t − r` with `r < 60` shows at most one
minute more than the exact label, never less. With `r = t mod 60` this is
Caelum's label; with `r < 30` it is the original's. Same error set {0, 1}. -/
theorem quantized_label_error (d r : Nat) (hr : r < 60) :
    d / 60 ≤ (d + r) / 60 ∧ (d + r) / 60 ≤ d / 60 + 1 := by
  omega

/-- The quantized label depends on `t` only through `t / 60`: it is
constant within a wall minute, so no wakeup inside a minute can change it. -/
theorem quantized_label_constant (R t₁ t₂ : Nat) (h : t₁ / 60 = t₂ / 60) :
    (R - (t₁ - t₁ % 60)) / 60 = (R - (t₂ - t₂ % 60)) / 60 := by
  have e₁ : t₁ - t₁ % 60 = 60 * (t₁ / 60) := by omega
  have e₂ : t₂ - t₂ % 60 = 60 * (t₂ / 60) := by omega
  rw [e₁, e₂, h]

/-! ## 4. Request counts per hour (idle, popup closed)

Original (Advanced Weather Widget 1.7.0, 15 min refresh, Open-Meteo +
FOSS alerts + NOAA SWPC + notification window): per cycle 1 forecast +
1 air quality + 5 SWPC + 1 alert area + `N` CAP documents + 2 hourly
(today, tomorrow) requests. Caelum: 1 forecast (current, hourly and daily
in one request) + 1 alert area per cycle, CAP documents only for alert ids
not seen before (`n` per hour, each also fetched by the original in the
same cycle), and the Kp forecast once a day (rounded up to 1 here). -/

def originalPerHour (N : Nat) : Nat := 4 * (1 + 1 + 5 + 1 + N + 2)
def caelumPerHour (n : Nat) : Nat := 4 * (1 + 1) + n + 1

theorem original_per_hour_no_alerts : originalPerHour 0 = 40 := rfl
theorem caelum_per_hour_no_alerts : caelumPerHour 0 = 9 := rfl

/-- Every CAP document Caelum fetches in an hour is one the original also
fetches that hour, so Caelum never makes more requests. -/
theorem caelum_le_original (N n : Nat) (h : n ≤ 4 * N) :
    caelumPerHour n ≤ originalPerHour N := by
  unfold caelumPerHour originalPerHour; omega

end CaelumWeather
