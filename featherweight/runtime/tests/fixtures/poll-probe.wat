;; The cross-host polling probe: a spec 11 guest that polls instead of
;; parking, so its recording is mostly repeat lines (spec 12, *Repeated
;; Operations*). Between two seeded uuid draws it drains an empty mailbox
;; ten times, runs six rounds of a two-operation cycle (a drain and a
;; shutdown check), and writes the same line to stdout four times; it
;; ends draining, so its last repeat line is written as its run ends.
;;
;; Recorded seeded under the native runtime; the browser host records the
;; same run to the same bytes, and both replay it and seek into the
;; middle of its repeat lines.
;;
;; Exit codes name the first expectation that failed.
(module
  (import "structfs" "read"
    (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write"
    (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
    (local.get $ptr))

  (data (i32.const 1100) "iso/random/uuid")              ;; 15
  (data (i32.const 1120) "iso/server/requests/pending")  ;; 27
  (data (i32.const 1150) "iso/shutdown/requested")       ;; 22
  (data (i32.const 1180) "iso/stdio/stdout")             ;; 16
  (data (i32.const 1200) "\22tick\22")                   ;; 6
  (data (i32.const 1232)
    "{\22name\22:\22poll-probe\22,\22serialization\22:\22application/json\22}") ;; 56

  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1232))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 56))
    (i32.const 0))

  (func $uuid (result i32)
    (call $read (i32.const 1100) (i32.const 15) (i32.const 1024)))
  (func $drain (result i32)
    (call $read (i32.const 1120) (i32.const 27) (i32.const 1024)))
  (func $shutdown (result i32)
    (call $read (i32.const 1150) (i32.const 22) (i32.const 1024)))
  (func $tick (result i32)
    (call $write (i32.const 1180) (i32.const 16)
      (i32.const 1200) (i32.const 6) (i32.const 1024)))

  (func (export "run") (result i32)
    (local $i i32)
    (if (call $uuid) (then (return (i32.const 1))))
    ;; ten empty drains
    (local.set $i (i32.const 0))
    (block $done
      (loop $again
        (br_if $done (i32.ge_u (local.get $i) (i32.const 10)))
        (if (call $drain) (then (return (i32.const 2))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $again)))
    ;; six rounds of drain, shutdown check
    (local.set $i (i32.const 0))
    (block $done
      (loop $again
        (br_if $done (i32.ge_u (local.get $i) (i32.const 6)))
        (if (call $drain) (then (return (i32.const 3))))
        (if (call $shutdown) (then (return (i32.const 4))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $again)))
    ;; four identical writes
    (local.set $i (i32.const 0))
    (block $done
      (loop $again
        (br_if $done (i32.ge_u (local.get $i) (i32.const 4)))
        (if (call $tick) (then (return (i32.const 5))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $again)))
    (if (call $uuid) (then (return (i32.const 6))))
    ;; draining to the end
    (local.set $i (i32.const 0))
    (block $done
      (loop $again
        (br_if $done (i32.ge_u (local.get $i) (i32.const 5)))
        (if (call $drain) (then (return (i32.const 7))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $again)))
    (i32.const 0)))
