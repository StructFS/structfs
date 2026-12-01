;; turn-stopper: a turn-driven guest that stops, and finishes once its
;; shutdown is requested (featherweight-runtime tests/turns_cross_host.rs).
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $turns (mut i32) (i32.const 0))
  (global (export "turn_stamp") (mut i64) (i64.const 0))
  (data (i32.const 1024) "iso/shutdown/requested")
  (data (i32.const 1100) "{\22turn\22:{\22unit\22:\22turns\22}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
    (if (i32.eq (global.get $turns) (i32.const 1)) (then (return (i32.const 3))))
    ;; `true` is the only answer starting with `t`.
    (if (i32.eqz (call $read (i32.const 1024) (i32.const 22) (i32.const 16)))
      (then (if (i32.eq (i32.load8_u (i32.load (i32.const 16))) (i32.const 116))
        (then (return (i32.const 2))))))
    (i32.const 3)))
