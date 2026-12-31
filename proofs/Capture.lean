/-
  Caelum capture gap.

  Core Lean 4 only: `lean proofs/Capture.lean`.

  * `Blit`  — reading an output mirror from the composed frame (C1): exact
              when no filtered element was composited into the primary
              buffer; a two-element counterexample when one was.
  * `Cost`  — blit `2·D` against re-render `(c+1)·D`, the saving and the
              crossover.
  * `Pipe`  — ScreenShot2 delivery: writing before the reply deadlocks once
              the image exceeds the pipe; replying first always progresses.
  * `Shot`  — Qt's line length for 32-bit formats is `4·w`, so `4·w·h`
              packed bytes is exactly what Spectacle reads.
  * `Meta`  — metadata casts: a pointer move changes no pixel; embedded
              casts damage both cursor rectangles.
-/

namespace Caelum.Capture

/-! ## Blit: the composed frame stands for a mirror

An image maps pixels to colours. An element draws over an image. A frame
lists its elements top first and composes them over the clear colour with
`foldr`, so the head is drawn last (on top).

DRM splits a frame into plane elements (cursor, overlays: always above)
and primary elements (composited into the swapchain buffer). Smithay's
`blit_frame_result` copies the primary buffer, then draws the plane
elements that are not in `filter` on top (`frame_result.rs`). The mirror
asks for the frame without the filtered elements (`output_elements` with
`with_cursor = false` drops the pointer). -/

namespace Blit

variable {P C E : Type}

/-- Compose a top-first element list over `base`. -/
def compose (draw : E → (P → C) → (P → C)) (base : P → C) (es : List E) : P → C :=
  es.foldr draw base

/-- What `blit_frame_result` produces: the primary composite, then the
unfiltered plane elements on top. -/
def blitFrame (draw : E → (P → C) → (P → C)) (base : P → C)
    (planes prim : List E) (keep : E → Bool) : P → C :=
  compose draw (compose draw base prim) (planes.filter keep)

/-- C1 is exact: if every primary element is kept (no filtered element was
composited), the blit equals composing the filtered frame. With `keep`
always true this is the cursor-wanted read; with `keep` false on the
pointer's ids it is the cursorless read (`capture_fill_composed`). -/
theorem blit_exact (draw : E → (P → C) → (P → C)) (base : P → C)
    (planes prim : List E) (keep : E → Bool)
    (h : ∀ e ∈ prim, keep e = true) :
    blitFrame draw base planes prim keep
      = compose draw base ((planes ++ prim).filter keep) := by
  unfold blitFrame compose
  rw [List.filter_append, List.foldr_append]
  have hp : prim.filter keep = prim := List.filter_eq_self.mpr h
  rw [hp]

/-- One pixel, colours `Nat`, elements `(id, colour)`: an element paints its
colour. -/
def paint : Nat × Nat → (Unit → Nat) → (Unit → Nat) := fun e _ _ => e.2

/-- The boundary: the pointer (id 1, colour 7) was composited into the
primary buffer over the wallpaper (id 0, colour 3) because the cursor plane
was not used. Filtering id 1 cannot remove it: the blit still shows 7, the
requested cursorless frame shows 3. -/
theorem blit_boundary :
    blitFrame paint (fun _ => 0) [] [(1, 7), (0, 3)] (fun e => e.1 != 1) ()
      ≠ compose paint (fun _ => 0) (([] ++ [(1, 7), (0, 3)]).filter (fun e => e.1 != 1)) () := by
  decide

end Blit

/-! ## Cost: per captured frame, `D` damaged pixels, `c` layers

Re-rendering the mirror moves `(c+1)·D` texels (the clear plus `c`
layers); a blit from the composed frame moves `2·D` (one read, one
write). -/

namespace Cost

def rerender (c d : Nat) : Nat := (c + 1) * d
def blit (d : Nat) : Nat := 2 * d

theorem blit_le_rerender (c d : Nat) (hc : 1 ≤ c) : blit d ≤ rerender c d := by
  unfold blit rerender
  exact Nat.mul_le_mul_right d (by omega)

theorem saving (c d : Nat) (hc : 1 ≤ c) : rerender c d - blit d = (c - 1) * d := by
  unfold blit rerender
  have : c + 1 = (c - 1) + 2 := by omega
  rw [this, Nat.add_mul, Nat.add_sub_cancel]

/-- The crossover: for `D > 0` the two cost the same exactly when `c = 1`. -/
theorem crossover (c d : Nat) (hd : 0 < d) : blit d = rerender c d ↔ c = 1 := by
  unfold blit rerender
  constructor
  · intro h
    have : 2 = c + 1 := Nat.eq_of_mul_eq_mul_right hd h
    omega
  · intro h; subst h; rfl

end Cost

/-! ## Pipe: ScreenShot2 delivery order

`n` bytes go through a pipe holding at most `cap` unread bytes. The
reader (Spectacle) opens the read end only after the reply. A state is
`(written, read, replied)`. -/

namespace Pipe

structure St where
  w : Nat
  r : Nat
  replied : Bool
deriving DecidableEq

/-- A write is possible while bytes remain and the pipe has room. -/
def canWrite (n cap : Nat) (s : St) : Prop := s.w < n ∧ s.w - s.r < cap
/-- The reader reads only after the reply. -/
def canRead (s : St) : Prop := s.replied = true ∧ s.r < s.w

/-- Writing everything first: the reply waits for the last byte. -/
def canReplyWriteFirst (n : Nat) (s : St) : Prop := s.replied = false ∧ s.w = n

def stuckWriteFirst (n cap : Nat) (s : St) : Prop :=
  ¬ canWrite n cap s ∧ ¬ canRead s ∧ ¬ canReplyWriteFirst n s

/-- After `cap` writes and no reply the compositor blocks forever (and
with it every client), whenever the image is larger than the pipe. -/
theorem write_first_stuck (n cap : Nat) (hn : cap < n) :
    stuckWriteFirst n cap ⟨cap, 0, false⟩ := by
  refine ⟨?_, ?_, ?_⟩
  · intro h; exact absurd h.2 (by simp)
  · intro h; exact absurd h.1 (by simp)
  · intro h; exact absurd h.2 (by simp; omega)

/-- Replying first: every unfinished state after the reply (`r ≤ w`, fewer
than `n` bytes read) has a step, a read or a write. -/
theorem reply_first_progress (n cap : Nat) (hcap : 0 < cap) (s : St)
    (hrep : s.replied = true) (hrw : s.r ≤ s.w) (hunfinished : s.r < n) :
    canRead s ∨ canWrite n cap s := by
  by_cases h : s.r < s.w
  · exact Or.inl ⟨hrep, h⟩
  · right
    have : s.r = s.w := by omega
    exact ⟨by omega, by omega⟩

end Pipe

/-! ## Shot: the bytes Spectacle reads

`QImage::bytesPerLine` for a `depth`-bit format is
`((depth·w + 31) / 32) · 4`; Spectacle reads `bytesPerLine · h`. -/

namespace Shot

def bytesPerLine (depth w : Nat) : Nat := ((depth * w + 31) / 32) * 4

theorem qimage_bytes_per_line (w : Nat) : bytesPerLine 32 w = 4 * w := by
  unfold bytesPerLine
  omega

theorem packed_size (w h : Nat) : bytesPerLine 32 w * h = 4 * w * h := by
  rw [qimage_bytes_per_line]

end Shot

/-! ## Meta: what a pointer move costs a cast

A cast frame is a function of the scene `s` and the pointer `q`. In
metadata (and hidden) mode it does not depend on `q`; in embedded mode it
differs from the scene only inside the cursor rectangle at `q`. -/

namespace Meta

variable {S Q P C : Type}

/-- Metadata: when only the pointer moves, no pixel changes, so the cast's
damage is empty and the frame carries only `spa_meta_cursor`. -/
theorem metadata_motion_free (f : S → Q → P → C)
    (indep : ∀ s q q' p, f s q p = f s q' p) (s : S) (q q' : Q) (p : P) :
    f s q p = f s q' p :=
  indep s q q' p

/-- Embedded: a pixel that changed when the pointer moved from `q` to `q'`
lies in the cursor rectangle at `q` or at `q'`. -/
theorem embedded_motion_cost (scene : S → P → C) (f : S → Q → P → C)
    (rect : Q → P → Bool)
    (outside : ∀ s q p, rect q p = false → f s q p = scene s p)
    (s : S) (q q' : Q) (p : P) (h : f s q p ≠ f s q' p) :
    rect q p = true ∨ rect q' p = true := by
  cases hq : rect q p with
  | true => exact Or.inl rfl
  | false =>
    cases hq' : rect q' p with
    | true => exact Or.inr rfl
    | false =>
      exact absurd ((outside s q p hq).trans (outside s q' p hq').symm) h

end Meta

#print axioms Blit.blit_exact
#print axioms Blit.blit_boundary
#print axioms Cost.blit_le_rerender
#print axioms Cost.saving
#print axioms Cost.crossover
#print axioms Pipe.write_first_stuck
#print axioms Pipe.reply_first_progress
#print axioms Shot.qimage_bytes_per_line
#print axioms Shot.packed_size
#print axioms Meta.metadata_motion_free
#print axioms Meta.embedded_motion_cost

end Caelum.Capture
