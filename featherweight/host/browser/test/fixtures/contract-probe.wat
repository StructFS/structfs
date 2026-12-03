;; The binding's guest-contract cases (featherweight-runtime's
;; tests/console.rs; the browser host's test/structfs-host.test.ts runs the
;; same binary). Each export answers its import's status, or traps.
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (import "structfs" "read_bytes" (func $read_bytes (param i32 i32 i32) (result i32)))
  (import "structfs" "write_bytes" (func $write_bytes (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  ;; Set, block_alloc hands out the memory's last byte, whatever the length.
  (global $stray (mut i32) (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (if (global.get $stray) (then (return (i32.const 65535))))
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                        (i32.const 7)) (i32.const -8)))
    (local.get $ptr))
  (data (i32.const 1040) "x")
  (data (i32.const 1056) "not a path")
  (data (i32.const 1088) "{\"serialization\":\"application/json\"}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1088))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
    (i32.const 0))
  (func (export "run") (result i32) (i32.const 0))
  ;; A write of 64 MiB + 1: over the transfer cap (traps).
  (func (export "oversized") (result i32)
    (call $write_bytes (i32.const 1040) (i32.const 1)
      (i32.const 0) (i32.const 67108865) (i32.const 1024)))
  ;; An answer block_alloc places past the memory's end (traps).
  (func (export "stray_alloc") (result i32)
    (global.set $stray (i32.const 1))
    (call $read_bytes (i32.const 1040) (i32.const 1) (i32.const 1024)))
  ;; A ret record past the memory's end (traps).
  (func (export "stray_ret") (result i32)
    (call $read (i32.const 1040) (i32.const 1) (i32.const 65532)))
  ;; Data outside memory at a valid path (traps).
  (func (export "wild_data") (result i32)
    (call $write_bytes (i32.const 1040) (i32.const 1)
      (i32.const -16) (i32.const 64) (i32.const 1024)))
  ;; Data outside memory at an invalid path: -7, the data never read.
  (func (export "wild_data_invalid_path") (result i32)
    (call $write (i32.const 1056) (i32.const 10)
      (i32.const -16) (i32.const 64) (i32.const 1024))))
