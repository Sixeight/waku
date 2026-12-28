/-
  Formal specification and machine-checked proofs for `git waku clean`
  interactive selector viewport math (`src/cmd/clean/selector.rs`).
-/

namespace WakuFormal.Viewport

def viewportCapacity (terminalRows : Nat) : Nat :=
  terminalRows - 4

def viewportStart (itemCount cursor capacity previousStart : Nat) : Nat :=
  if capacity == 0 then
    itemCount
  else
    let lastStart := itemCount - capacity
    let prev := min previousStart lastStart
    if cursor >= itemCount then
      lastStart
    else if cursor < prev then
      cursor
    else if cursor >= prev + capacity then
      min ((cursor + 1) - capacity) lastStart
    else
      prev

def visibleEnd (itemCount start capacity : Nat) : Nat :=
  min (start + capacity) itemCount

def lineCount (itemCount start capacity : Nat) : Nat :=
  if capacity == 0 then
    1
  else
    visibleEnd itemCount start capacity - start + 3

/-- `viewportStart` never exceeds `itemCount`. -/
theorem viewport_start_le_item_count (itemCount cursor capacity previousStart : Nat) :
    viewportStart itemCount cursor capacity previousStart ≤ itemCount := by
  unfold viewportStart
  split
  · exact Nat.le_refl _
  · dsimp only
    split
    · omega
    · split
      · omega
      · split <;> omega

/-- When `capacity > 0`, `viewportStart` is bounded by `itemCount - capacity`. -/
theorem viewport_start_le_last_start (itemCount cursor capacity previousStart : Nat)
    (hCap : capacity > 0) :
    viewportStart itemCount cursor capacity previousStart ≤ itemCount - capacity := by
  unfold viewportStart
  have hNe : (capacity == 0) = false := by
    simp only [beq_eq_false_iff_ne]
    omega
  simp only [hNe, Bool.false_eq_true, ↓reduceIte]
  split
  · omega
  · split
    · omega
    · split <;> omega

/-- When `capacity > 0` and `cursor < itemCount`, the cursor is ALWAYS inside
    the visible window `[start, visibleEnd)`. -/
theorem cursor_always_visible (itemCount cursor capacity previousStart : Nat)
    (hCap : capacity > 0) (hCursor : cursor < itemCount) :
    let s := viewportStart itemCount cursor capacity previousStart
    s ≤ cursor ∧ cursor < visibleEnd itemCount s capacity := by
  dsimp only
  unfold viewportStart visibleEnd
  have hNe : (capacity == 0) = false := by
    simp only [beq_eq_false_iff_ne]
    omega
  simp only [hNe, Bool.false_eq_true, ↓reduceIte]
  split
  · omega
  · split
    · constructor <;> omega
    · split
      · constructor <;> omega
      · constructor <;> omega

/-- When `capacity > 0` and `cursor >= itemCount` (confirm row), the viewport
    always displays the tail of the list (`visibleEnd = itemCount`). -/
theorem confirm_row_shows_tail (itemCount cursor capacity previousStart : Nat)
    (hCap : capacity > 0) (hCursor : cursor ≥ itemCount) :
    let s := viewportStart itemCount cursor capacity previousStart
    visibleEnd itemCount s capacity = itemCount := by
  dsimp only
  unfold viewportStart visibleEnd
  have hNe : (capacity == 0) = false := by
    simp only [beq_eq_false_iff_ne]
    omega
  simp only [hNe, Bool.false_eq_true, ↓reduceIte, hCursor]
  omega

/-- `replace_line` in `selector.rs` computes `remaining = line_count - line` for
    candidate line `line = index - start + 2` and then calls `move_cursor_down(remaining - 1)`.
    This proves `remaining >= 1` (no subtraction underflow / panic) for every visible index! -/
theorem replace_line_candidate_safe (itemCount start capacity index : Nat)
    (hCap : capacity > 0)
    (hLo : start ≤ index)
    (hHi : index < visibleEnd itemCount start capacity) :
    let line := index - start + 2
    let lc := lineCount itemCount start capacity
    line < lc := by
  dsimp only
  unfold lineCount
  have hNe : (capacity == 0) = false := by
    simp only [beq_eq_false_iff_ne]
    omega
  simp only [hNe, Bool.false_eq_true, ↓reduceIte]
  omega

/-- `lineCount` is always at least 1, so footer replacement (`line = lineCount - 1`)
    always has `remaining = 1` and never underflows. -/
theorem line_count_pos (itemCount start capacity : Nat) :
    lineCount itemCount start capacity ≥ 1 := by
  unfold lineCount
  split <;> omega

end WakuFormal.Viewport
