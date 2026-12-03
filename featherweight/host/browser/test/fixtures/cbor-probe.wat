;; A guest that declares application/cbor (featherweight/tests/browser_cbor.rs
;; assembles it; the browser host's test/cbor.test.ts runs it). Each export
;; answers its import's status; the answer's ret record is at 1024.
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (import "structfs" "read_bytes" (func $read_bytes (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                        (i32.const 7)) (i32.const -8)))
    (local.get $ptr))
  (data (i32.const 1040) "k")
  ;; {"b": h'0102', "a": 1}, keys out of order: the host reads any order.
  (data (i32.const 1056) "\a2\61\62\42\01\02\61\61\01")
  ;; A reserved head: not CBOR.
  (data (i32.const 1072) "\1c")
  (data (i32.const 1088) "{\"serialization\":\"application/cbor\"}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1088))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
    (i32.const 0))
  (func (export "run") (result i32) (i32.const 0))
  (func (export "write_map") (result i32)
    (call $write (i32.const 1040) (i32.const 1) (i32.const 1056) (i32.const 9) (i32.const 1024)))
  (func (export "write_bad") (result i32)
    (call $write (i32.const 1040) (i32.const 1) (i32.const 1072) (i32.const 1) (i32.const 1024)))
  (func (export "read_back") (result i32)
    (call $read (i32.const 1040) (i32.const 1) (i32.const 1024)))
  (func (export "read_bytes_back") (result i32)
    (call $read_bytes (i32.const 1040) (i32.const 1) (i32.const 1024))))
