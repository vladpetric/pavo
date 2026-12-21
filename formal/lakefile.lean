import Lake
open Lake DSL

package pavo_formal

lean_lib Pavo

@[default_target]
lean_exe check where
  root := `Main
