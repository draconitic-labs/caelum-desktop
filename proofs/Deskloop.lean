/-
  Caelum: Deskloop without Plasma.
  Core Lean 4 only (no Mathlib). Each section backs one decision there.

  Check: lean proofs/Deskloop.lean
-/

namespace Deskloop

/-! ## 1. What a frame costs to move (D2: the dmabuf path)

Per frame of `b` bytes (1920×1080×4 = 8 294 400). Mailbox path: the
renderer reads the texture back over PCIe into a pixel buffer and copies it
into the mailbox on the CPU; the compositor reads the shm pages on the CPU
and uploads them over PCIe into a texture. Dmabuf path: one GPU blit from
the renderer's texture into a slot (read and write in VRAM); the compositor
samples the slot itself. -/

structure Cost where
  pcie : Nat
  cpu : Nat
  vram : Nat
  deriving DecidableEq, Repr

/-- `glGetTexImage` into a PBO (PCIe), `memcpy` into the slot (CPU read +
write), the compositor's upload (CPU read, PCIe). -/
def mailbox (b : Nat) : Cost := { pcie := 2 * b, cpu := 3 * b, vram := 2 * b }

/-- `glBlitFramebuffer` into the slot: read and write in VRAM. -/
def dmabuf (b : Nat) : Cost := { pcie := 0, cpu := 0, vram := 2 * b }

/-- The dmabuf path moves nothing over PCIe or through the CPU, for any
frame size; the VRAM traffic is the same as the mailbox path's (the
readback reads the texture once, the upload writes it once). -/
theorem dmabuf_moves_no_host_bytes (b : Nat) :
    (dmabuf b).pcie = 0 ∧ (dmabuf b).cpu = 0 ∧ (dmabuf b).vram = (mailbox b).vram := by
  simp [dmabuf, mailbox]

/-- At 1920×1080 and 60 frames a second the mailbox path moves about 1 GB/s
over PCIe and 1.5 GB/s through the CPU's memory. -/
theorem mailbox_at_60_fps :
    (mailbox (1920 * 1080 * 4)).pcie * 60 = 995328000 ∧
    (mailbox (1920 * 1080 * 4)).cpu * 60 = 1492992000 := by
  decide

/-! ## 2. Rewriting a slot as late as possible (D2: when the compositor may
still read a released slot)

`FrameMailbox::reserve` tries `next, next+1, next+2 (mod 3)`, advancing
`next` on every try, and skips the published slot. In steady state every
first try succeeds, so frame `n` goes to slot `n mod 3` and the published
slot is the previous frame's. The slot frame `n+1` overwrites is the one
frame `n-2` was published in: two frame periods after that publish, one
after the compositor's release of it at the next attach. Without implicit
sync (NVIDIA) that period is what the compositor's last read of the slot
has to finish in. -/

/-- The slot reserved for frame `n+1` is never the published one (frame
`n`'s). -/
theorem reserve_skips_published (n : Nat) : (n + 1) % 3 ≠ n % 3 := by
  omega

/-- ...and it is the slot of frame `n-2`, two frames old. -/
theorem reserve_reuses_oldest (n : Nat) : (n + 3) % 3 = n % 3 := by
  omega

/-- Neither of the two frames shown before it (`n+1`, `n+2`) was in it:
each slot is rewritten every third frame. -/
theorem three_frames_apart (n : Nat) :
    (n + 1) % 3 ≠ n % 3 ∧ (n + 2) % 3 ≠ n % 3 := by
  omega

/-! ## 3. Holding exactly while no wallpaper is visible (D1)

Each frame of an output, the compositor's damage tracker computes every
element's visible area: its rectangle minus the opaque regions above it.
`background_after_render` sums it over the background layer's surfaces and
sends `BackgroundVisible` only when `area > 0` changes. The shell's copy is
the last message received (or what it had). -/

/-- One frame: the new state and the messages it sends. -/
def step (prev : Option Bool) (area : Nat) : Option Bool × List Bool :=
  if prev = some (decide (area > 0)) then (prev, []) else (some (decide (area > 0)), [decide (area > 0)])

/-- A run of frames. -/
def run : Option Bool → List Nat → Option Bool × List Bool
  | p, [] => (p, [])
  | p, a :: as =>
    let s := step p a
    let r := run s.1 as
    (r.1, s.2 ++ r.2)

/-- What the shell believes after receiving `ms`, starting from `p`. -/
def receive (p : Option Bool) (ms : List Bool) : Option Bool :=
  ms.foldl (fun _ m => some m) p

theorem receive_append (p : Option Bool) (xs ys : List Bool) :
    receive p (xs ++ ys) = receive (receive p xs) ys := by
  simp [receive, List.foldl_append]

theorem step_receive (p : Option Bool) (a : Nat) :
    receive p (step p a).2 = (step p a).1 := by
  unfold step receive
  split <;> simp_all

/-- The shell always holds the compositor's state: after any run of frames
its copy equals the compositor's. -/
theorem shell_agrees (p : Option Bool) (as : List Nat) :
    receive p (run p as).2 = (run p as).1 := by
  induction as generalizing p with
  | nil => rfl
  | cons a as ih =>
    simp only [run, receive_append, step_receive, ih]

/-- The compositor's state after a frame is that frame's `area > 0`. -/
theorem state_is_last_frame (p : Option Bool) (as : List Nat) (a : Nat) :
    (run p (as ++ [a])).1 = some (decide (a > 0)) := by
  induction as generalizing p with
  | nil =>
    simp only [List.nil_append, run, step]
    split <;> simp_all
  | cons x xs ih => simp only [List.cons_append, run, ih]

/-- So the shell holds (`hold := !visible`) exactly when the last frame
showed no wallpaper pixel. -/
theorem hold_iff_covered (p : Option Bool) (as : List Nat) (a : Nat) :
    receive p (run p (as ++ [a])).2 = some false ↔ a = 0 := by
  rw [shell_agrees, state_is_last_frame]
  simp

/-- At most one message per frame, and none for a frame that changes
nothing. -/
theorem messages_le_frames (p : Option Bool) (as : List Nat) :
    (run p as).2.length ≤ as.length := by
  induction as generalizing p with
  | nil => simp [run]
  | cons a as ih =>
    simp only [run, List.length_append, List.length_cons]
    have h := ih (step p a).1
    have : (step p a).2.length ≤ 1 := by unfold step; split <;> simp
    omega

/-! ## 4. Crossfading without restacking (D4)

Two planes: `top` above `bottom`, alpha in `0..n` (the alpha modifier's
multiplier, scaled). Over opaque frames the result is
`a·top + (n-a)·bottom`. When the new feed lands on the top plane it rises
from 0; when it lands on the bottom plane the old one on top falls to 0
instead. Both give `t·new + (n-t)·old` at every step, so `arrive` never has
to move a subsurface (a parent-commit operation). -/

/-- Opaque top over opaque bottom at alpha `a` of `n`. -/
def blend (n a top bottom : Nat) : Nat := a * top + (n - a) * bottom

theorem crossfade_same_either_way (n t new old : Nat) (h : t ≤ n) :
    blend n t new old = blend n (n - t) old new := by
  unfold blend
  have : n - (n - t) = t := by omega
  rw [this, Nat.add_comm]

/-- The fade starts at the old picture and ends at the new one. -/
theorem crossfade_ends (n new old : Nat) :
    blend n 0 new old = n * old ∧ blend n n new old = n * new := by
  unfold blend
  simp

/-! ## 5. Why frame pacing is left alone (where this slice stops)

The renderer ticks every `p` µs (`1000/fps` ms, rounded down); the output
refreshes every `v` µs. Frame `k` reaches the screen at vblank
`⌊k·p/v⌋`. If every frame spanned the same number of vblanks, `v` would
divide `p`: at 60 fps (p = 16000) on a 239.76 Hz output (v = 4171) frames
must alternate between 3 and 4 vblanks. Even spacing needs the renderer
clocked by the compositor's frame callbacks, which is the renderer's own
work (the scene engine has `setOutputRefreshMillihertz`). -/

/-- Constant vblank spans `c` force `⌊k·p/v⌋ = k·c`. -/
theorem spans_sum (p v c : Nat) (hc : ∀ k, (k + 1) * p / v - k * p / v = c)
    (mono : ∀ k, k * p / v ≤ (k + 1) * p / v) : ∀ k, k * p / v = k * c := by
  intro k
  induction k with
  | zero => simp
  | succ k ih =>
    have h1 := hc k
    have h2 := mono k
    have hs : (k + 1) * c = k * c + c := Nat.succ_mul k c
    rw [hs]
    omega

theorem even_spans_need_divisibility (p v c : Nat) (hv : 0 < v)
    (hc : ∀ k, (k + 1) * p / v - k * p / v = c) : v ∣ p := by
  have mono : ∀ k, k * p / v ≤ (k + 1) * p / v := fun k =>
    Nat.div_le_div_right (Nat.mul_le_mul_right p (Nat.le_succ k))
  have h := spans_sum p v c hc mono v
  rw [Nat.mul_div_cancel_left p hv] at h
  exact ⟨c, h⟩

/-- The user's setup: 16 000 µs frames do not divide into 4171 µs
vblanks. -/
theorem sixty_two_on_240_judders : ¬ (4171 ∣ 16000) := by decide

end Deskloop
