/-
  Caelum wallpaper engine (`crates/caelum-wallpaper`): the timing and
  buffering claims its design rests on. Core Lean 4 only (no Mathlib).


  Check: lean proofs/Wallpaper.lean
-/

namespace CaelumWallpaper

/-! ## 1. Wrapping the shader clock without a seam

`iTime` is a 32-bit float. Its spacing at `t` seconds is `2^(e-23)` for
`t ∈ [2^e, 2^(e+1))`: 0.24 ms below 4096 s, but a whole 1/60 s frame step
by `2^17` s (36 h), when motion would stutter. So the engine hands shaders
`t mod W`. A wrap is invisible exactly when the picture is periodic with a
period dividing `W`: the engine takes `W` as the largest multiple of the
package's `period` not above 4096 s, and AUTHORING.md asks for motion
periodic in it.

Time is counted in ticks here (any unit: the frame clock is discrete). -/

/-- Shifting by whole periods changes nothing. -/
theorem periodic_mul {α : Type} (f : Nat → α) (p : Nat) (hf : ∀ t, f (t + p) = f t) :
    ∀ k t, f (t + k * p) = f t := by
  intro k
  induction k with
  | zero => intro t; simp
  | succ k ih =>
    intro t
    rw [Nat.succ_mul, ← Nat.add_assoc, hf, ih]

/-- The wrap is seamless: a picture with period `p` looks the same at the
wrapped time `t mod (n·p)` as at `t`. -/
theorem wrap_seamless {α : Type} (f : Nat → α) (p n : Nat) (hf : ∀ t, f (t + p) = f t) :
    ∀ t, f (t % (n * p)) = f t := by
  intro t
  have h := Nat.mod_add_div t (n * p)
  have hk : t / (n * p) * n * p = n * p * (t / (n * p)) := by
    rw [Nat.mul_assoc, Nat.mul_comm]
  have e := periodic_mul f p hf (t / (n * p) * n) (t % (n * p))
  rw [hk, h] at e
  exact e.symm

/-- Boundary: without periodicity the wrap shows. Here `f t = t` (motion
that never repeats) differs across the wrap at `W = 4`. -/
theorem aperiodic_wrap_shows : ∃ t : Nat, (fun x : Nat => x) (t % 4) ≠ (fun x : Nat => x) t :=
  ⟨4, by decide⟩

/-! ## 2. Even pacing: frames on whole numbers of vblanks

A display refreshing `R` times a second shows frame `i` of an `f` fps
animation at the first vblank at or after `i/f` s, vblank
`s i = ⌈i·R/f⌉`. The engine instead aims every frame `k = round(R/f)`
vblanks after the last (commit-timing targets), so the gap is always `k`.
These theorems say why: the absolute schedule's gaps are all equal only
when `f` divides `R`; otherwise some frame lasts longer than another (60
fps on a 239.76 Hz panel, or 24 fps on 60 Hz: judder). -/

/-- The vblank that shows frame `i` under the absolute schedule. -/
def vblank (R f i : Nat) : Nat := (i * R + f - 1) / f

/-- After `f` frames the absolute schedule has advanced exactly `R`
vblanks (one second). -/
theorem vblank_one_second (R f : Nat) (hf : 0 < f) : vblank R f f = R := by
  unfold vblank
  have h1 : f * R + f - 1 = f * R + (f - 1) := by omega
  rw [h1, Nat.mul_add_div hf, Nat.div_eq_of_lt (by omega : f - 1 < f), Nat.add_zero]

/-- If every one of the first `n` gaps is `c`, the schedule advanced `n·c`. -/
theorem constant_gaps (s : Nat → Nat) (c : Nat) :
    ∀ n, (∀ i, i < n → s (i + 1) = s i + c) → s n = s 0 + n * c := by
  intro n
  induction n with
  | zero => intro _; simp
  | succ n ih =>
    intro h
    rw [h n (by omega), ih (fun i hi => h i (by omega)), Nat.succ_mul, Nat.add_assoc]

/-- Judder: when `f` does not divide `R`, the absolute schedule's first `f`
gaps are not all equal. -/
theorem absolute_schedule_judders (R f : Nat) (hf : 0 < f) (hnd : R % f ≠ 0) :
    ¬ ∃ c, ∀ i, i < f → vblank R f (i + 1) = vblank R f i + c := by
  intro ⟨c, hc⟩
  have h := constant_gaps (vblank R f) c f hc
  rw [vblank_one_second R f hf] at h
  have h0 : vblank R f 0 = 0 := by
    unfold vblank
    simp only [Nat.zero_mul, Nat.zero_add]
    exact Nat.div_eq_of_lt (by omega)
  rw [h0, Nat.zero_add] at h
  apply hnd
  rw [h, Nat.mul_comm]
  exact Nat.mul_mod_left c f

/-- The engine's schedule: frame `i` at vblank `s0 + i·k`. Every gap is
`k`, whatever the refresh rate. -/
theorem even_pacing (s0 k i : Nat) : (s0 + (i + 1) * k) = (s0 + i * k) + k := by
  rw [Nat.succ_mul, Nat.add_assoc]

/-- Its rate is `R/k`, the nearest whole divisor: on 239.76 Hz a 60 fps
package runs every 4th vblank, 59.94 fps, 0.1 % slow and perfectly even.
(Numerically: |239.76/4 − 60| = 0.06 < 1.) Stated in hundredths of Hz. -/
theorem snapped_rate_close : (23976 / 4 : Nat) = 5994 ∧ 6000 - 5994 < 100 := by decide

/-! ## 3. Three buffers per output never wait

At any moment the compositor holds at most two of an output's buffers:
the one on screen and one committed for a later vblank (a commit-timing
target). Smithay releases the on-screen one when the queued one replaces
it. A third buffer is then always free to draw into, so the engine never
blocks on the compositor; with two, the engine would wait a whole frame
whenever one is queued (compare `Desktop.lean` `double_buffer_blocks`). -/

theorem three_buffers_never_wait (shown queued : Fin 3) :
    ∃ free : Fin 3, free ≠ shown ∧ free ≠ queued := by
  revert shown queued; decide

theorem two_buffers_can_wait : ∃ shown queued : Fin 2, ∀ b : Fin 2, b = shown ∨ b = queued :=
  ⟨0, 1, by decide⟩

/-! ## 4. Covered means no frames

The compositor answers the frame callbacks of a hidden surface anyway,
after a 990 ms throttle and from a 1 s keepalive armed by the hidden
surface's own commits; a client that redraws on every callback therefore
keeps drawing about once a second while covered: `⌊L/0.99⌋` frames in `L`
seconds. With `background_visible` the engine asks for no callback and
draws nothing while hidden: at most the one frame already in flight.

Model: per tick the engine draws iff it is shown or a frame is in
flight; it starts no new frame while hidden. -/

/-- Frames drawn over `n` hidden ticks, starting with `inflight` frames in
flight (0 or 1), when nothing new starts while hidden. -/
def hiddenFrames : Nat → Nat → Nat
  | 0, _ => 0
  | n + 1, inflight => inflight + hiddenFrames n 0

theorem covered_draws_at_most_inflight (n inflight : Nat) :
    hiddenFrames n inflight ≤ inflight := by
  cases n with
  | zero => simp [hiddenFrames]
  | succ n =>
    have h : ∀ m, hiddenFrames m 0 = 0 := by
      intro m
      induction m with
      | zero => rfl
      | succ m ih => simp [hiddenFrames, ih]
    simp [hiddenFrames, h]

/-- Without the signal: one frame per throttle period (99 ticks of 10 ms)
of the `n` ticks hidden. An hour covered is 3636 frames instead of ≤ 1. -/
theorem throttle_frames_per_hour : 360000 / 99 = 3636 := by decide

end CaelumWallpaper
