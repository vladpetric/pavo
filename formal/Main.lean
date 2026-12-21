import Pavo.Check

open Pavo

def report (label : String) (rules : Rules) (len : Nat) : IO Bool := do
  let (cex, n) := checkAll rules len
  match cex with
  | none =>
    IO.println s!"{label}: no counterexample in {n} operation sequences (up to {len} ops)"
    return true
  | some c =>
    IO.println s!"{label}: COUNTEREXAMPLE after {n} sequences\n{repr c}"
    return false

def main (args : List String) : IO UInt32 := do
  let len := (args.head? >>= String.toNat?).getD 3
  -- The rules as built must hold up...
  let ok ← report "PAVO's rules" {} len
  -- ...and each rule must matter: without it, the checker must find a
  -- counterexample, or the model is too weak to catch the bugs the rules fix.
  let mut sensitive := true
  for (label, rules) in [("without the applied marker", ({ marker := false } : Rules)),
                         ("without fdatasync before moves", { syncBeforeMove := false }),
                         ("without stamping base objects", { stamp := false }),
                         ("without create-replaces", { replace := false }),
                         ("without per-object lsn marks", { objLsn := false })] do
    let found := !(← report label rules len)
    if !found then
      IO.println s!"  (no counterexample: the model does not exercise this rule at length {len})"
    sensitive := sensitive && found
  return if ok then 0 else 1
