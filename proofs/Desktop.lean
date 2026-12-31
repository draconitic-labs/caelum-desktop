/-
  Caelum desktop: the wallpaper and the desktop icons.
  Core Lean 4 only (no Mathlib). 

  Check: lean proofs/Desktop.lean
-/

namespace CaelumDesktop

/-! ## 1. Holding a Deskloop mailbox slot while the compositor reads it

Deskloop's renderer publishes into three slots. `publish` tries the slots
`next, next+1, next+2 (mod 3)`, skips the published one, and writes the
first whose mutex it can `trylock`; it never blocks. Caelum attaches a slot
to its wallpaper surface *in place* and keeps that slot's mutex locked
until the compositor releases the `wl_buffer`, so the renderer can never
overwrite pixels the compositor may still read.

`held` is the set of slots Caelum holds; `p` the published one. -/

/-- The renderer's three tries starting anywhere reach every slot. -/
theorem tries_cover_all (n i : Fin 3) :
    i = n ∨ i = n + 1 ∨ i = n + 2 := by
  revert n i; decide

/-- Holding one slot (the attached one) never blocks the renderer: some
slot is neither published nor held, and by `tries_cover_all` one of its
three tries reaches it. -/
theorem one_held_leaves_a_slot (p h : Fin 3) : ∃ i : Fin 3, i ≠ p ∧ i ≠ h := by
  revert p h; decide

/-- Boundary: two held slots plus a third published one leave nothing. This
is the transient between attaching a new slot and the compositor's release
of the previous one, so Caelum unlocks a slot as soon as its release arrives
(Smithay sends it while handling the next commit). The renderer then drops
that one frame and publishes on its next tick; it never waits. -/
theorem two_held_can_block : ∃ p a b : Fin 3, ∀ i : Fin 3, i = p ∨ i = a ∨ i = b :=
  ⟨0, 1, 2, by decide⟩

/-- Why a double-buffered mailbox would not do: with two slots, holding the
current one while a newer one is published leaves the renderer nothing, on
every frame, until the next attach. Three slots are the least that allow
in-place attachment without stalling the renderer. -/
theorem double_buffer_blocks : ∃ p h : Fin 2, p ≠ h ∧ ∀ i : Fin 2, i = p ∨ i = h :=
  ⟨0, 1, by decide, by decide⟩

/-! ## 2. Bottom-up frames without a copy

The renderer reads its OpenGL texture back bottom row first, so row `y` of
a slot is screen row `H-1-y`. `wl_shm` strides must be positive, so the
flip cannot be a negative stride. `wl_surface.set_buffer_transform` with
`flipped_180` (wayland.xml: "flipped" is a 180° flip around a vertical axis,
then a 180° rotation) is exactly a vertical mirror, and the compositor
applies its inverse when sampling: no pixel is moved by the client. -/

def flipX (W : Nat) (q : Nat × Nat) : Nat × Nat := (W - 1 - q.1, q.2)
def rot180 (W H : Nat) (q : Nat × Nat) : Nat × Nat := (W - 1 - q.1, H - 1 - q.2)
def flipY (H : Nat) (q : Nat × Nat) : Nat × Nat := (q.1, H - 1 - q.2)

theorem flipped_180_is_vertical_mirror (W H x y : Nat) (hx : x < W) :
    rot180 W H (flipX W (x, y)) = flipY H (x, y) := by
  simp only [flipX, rot180, flipY]
  have : W - 1 - (W - 1 - x) = x := by omega
  rw [this]

/-- The vertical mirror is its own inverse, so "the compositor applies the
inverse" restores screen order. -/
theorem vertical_mirror_involutive (H x y : Nat) (hy : y < H) :
    flipY H (flipY H (x, y)) = (x, y) := by
  simp only [flipY]
  have : H - 1 - (H - 1 - y) = y := by omega
  rw [this]

/-! ## 3. Finding new frames: hit re-arms one period later, miss retries soon

The mailbox has no wake-up (Deskloop stores the published index with a plain
atomic store), so Caelum must look. Plasma's bridge looks every 16 ms, always.
Caelum looks only while the wallpaper plays and is shown, and schedules a
look `P` after a hit and `r` after a miss (`P` = the renderer's interval,
`r` = 2 ms). Model: the renderer publishes frame `k` at `a + k*P`. -/

/-- After a hit at `t` on frame `k` (published `L = t - (a+kP)` earlier),
the look at `t + P` finds frame `k+1` with the same latency `L`: with
periodic publishing a hit is followed by a hit, one wake-up per frame. -/
theorem hit_keeps_phase (a k P t : Nat) (h : a + k * P ≤ t) :
    a + (k + 1) * P ≤ t + P ∧ (t + P) - (a + (k + 1) * P) = t - (a + k * P) := by
  rw [Nat.succ_mul]
  omega

/-- After a miss at `u` (the next frame is published at `p > u`), retrying
every `r` finds it within `r` of its publication: the first retry at or
after `p` is `u + j*r` with `j = ⌈(p-u)/r⌉`. Latency stays below `r`. -/
theorem retry_latency_lt (u p r : Nat) (hr : 0 < r) (hup : u < p) :
    let j := (p - u + r - 1) / r
    p ≤ u + j * r ∧ u + j * r < p + r := by
  intro j
  have h1 := Nat.div_add_mod (p - u + r - 1) r
  have h2 := Nat.mod_lt (p - u + r - 1) hr
  have hj : r * j + (p - u + r - 1) % r = p - u + r - 1 := h1
  rw [Nat.mul_comm] at hj
  omega

/-- A fixed 16 ms timer (Plasma's bridge) wakes `1000/16` times a second
whether or not frames arrive; Caelum's schedule wakes once per frame while
playing and not at all while held or hidden. -/
theorem plasma_bridge_wakeups : 1000 / 16 = 62 ∧ 1000 % 16 = 8 := by decide

/-! ## 4. Plasma's desktop grid

`FolderView.qml` (Plasma 6.8): for the root view of a containment,

  iconWidth  = icon + 2*gridUnit + 2*smallSpacing
  minWidth   = max(iconWidth, 16 * (2*labelWidth + 4))
  cellWidth  = minWidth  + ⌊(W mod minWidth)  / ⌊W/minWidth⌋⌋
  iconHeight = icon + gridUnit*textLines + 3*smallSpacing
  cellHeight = iconHeight + ⌊(H mod iconHeight) / ⌊H/iconHeight⌋⌋

with smallSpacing 4, labelWidth 1 and textLines 2 (defaults), on the
available screen 1920×1034 (1080 minus the 46 px panel). -/

def cellW (icon g W : Nat) : Nat :=
  let m := max (icon + 2 * g + 8) (16 * (2 * 1 + 4))
  m + (W - (W / m) * m) / (W / m)

def cellH (icon g H : Nat) : Nat :=
  let m := icon + g * 2 + 12
  m + (H - (H / m) * m) / (H / m)

def cols (icon g W : Nat) : Nat := W / max (icon + 2 * g + 8) (16 * (2 * 1 + 4))
def rows (icon g H : Nat) : Nat := H / (icon + g * 2 + 12)

/-- The user's grid: 20 columns × 10 rows of 96×103 cells, for either
gridUnit Kirigami can derive from Noto Sans 10 pt (18 or 20), so the
result does not hang on font metrics. This matches the saved header
`"10","20"` (numStripes, perStripe) of `positions`. -/
theorem grid_1080 :
    (cols 48 18 1920, rows 48 18 1034, cellW 48 18 1920, cellH 48 18 1034) = (20, 10, 96, 103) ∧
    (cols 48 20 1920, rows 48 20 1034, cellW 48 20 1920, cellH 48 20 1034) = (20, 10, 96, 103) := by
  decide

/-- `iconSize=2` is 48 px (`FolderTools.js`: smallMedium, medium, large…;
`main.xml`: "2 = 48px"). Read as 32 px, the grid would have 12 rows, not
the 10 Plasma saved: the importer's table was off by one step. -/
theorem icon32_contradicts_saved_rows : rows 32 18 1034 = 12 ∧ rows 32 20 1034 = 12 := by
  decide

/-! ## 5. Cover crop stays inside the image

To fill a `W×H` output from a `w×h` image without distortion, take the
largest centred crop with the output's aspect: if the output is wider
(`H*w ≤ W*h`) the crop is `w × ⌊w*H/W⌋`, else `⌊h*W/H⌋ × h`. -/

theorem cover_crop_height_fits (w h W H : Nat) (hw : H * w ≤ W * h) :
    w * H / W ≤ h := by
  apply Nat.div_le_of_le_mul
  rw [Nat.mul_comm w H]
  exact hw

theorem cover_crop_width_fits (w h W H : Nat) (hw : W * h ≤ H * w) :
    h * W / H ≤ w := by
  apply Nat.div_le_of_le_mul
  rw [Nat.mul_comm h W]
  exact hw

end CaelumDesktop
