---
kernel: lean
---

# Proofs, step by step

A cell marked `.steps` shows every tactic, the goal it was given, and what it changed: hypotheses and goals it took away (−) and brought (+), or a tick where it closed a goal. Click a proof's heading to fold it to one line, or a step to fold its goals and the steps inside it.

## Taking a conjunction apart

```lean {.steps}
theorem and_swap (p q : Prop) (h : p ∧ q) : q ∧ p := by
  obtain ⟨hp, hq⟩ := h
  constructor
  · exact hq
  · exact hp
```

## Induction

Each case of the induction sits under it.

```lean {.steps}
theorem zero_add' (n : Nat) : 0 + n = n := by
  induction n with
  | zero => rfl
  | succ k ih =>
    rw [Nat.add_succ, ih]
```

## Rewriting a chain of equalities

```lean {.steps}
theorem chain (a b c : Nat) (h₁ : a = b) (h₂ : b = c) : a + 0 = c := by
  rw [Nat.add_zero]
  rw [h₁]
  exact h₂
```

## An unfinished proof

The steps stop where the proof does.

```lean {.steps}
theorem unfinished (a b : Nat) : a + b = b + a := by
  induction a with
  | zero => simp
  | succ n ih => sorry
```
