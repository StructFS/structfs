;; The cross-host network probe: a spec 11 guest granted the network
;; profile (spec 15) at services/network, speaking the tagged Value JSON
;; profile so it can read byte strings. Over its own loopback it listens,
;; connects to itself, arms a watch on the aggregate lens and parks on the
;; mailbox for it, accepts, sends `ping`, echoes what it received (the rx
;; answer's bytes written back verbatim as the tx payload: in the tagged
;; profile both are the same Bytes document), half-closes, reads to EOF
;; on both ends, and reads its node, its policy and a descriptor.
;;
;; Recorded under the native runtime (`fw`'s own $net grant) and replayed
;; by the browser host, and vice versa
;; (featherweight/tests/browser_network.rs). Its operations are a table:
;; {kind (0 read, 1 write), path ptr, path len, data ptr (-1: the last
;; answer), data len, expected status}; the exit code is the index + 1 of
;; the first operation answering another status.
(module
  (import "structfs" "read"
    (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write"
    (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 8192))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
    (local.get $ptr))

  (data (i32.const 1100)
    "{\22name\22:\22net-probe\22,\22serialization\22:\22application/vnd.structfs.value+json;version=1\22}") ;; 84

  (data (i32.const 2048) "services/network/tcp/listen") ;; 27
  (data (i32.const 2080) "[\22structfs-value\22,1,[\22map\22,[[\22port\22,[\22int\22,\227\22]]]]]") ;; 51
  (data (i32.const 2136) "services/network/tcp/connect") ;; 28
  (data (i32.const 2168) "[\22structfs-value\22,1,[\22map\22,[[\22to\22,[\22string\22,\22localhost:7\22]]]]]") ;; 62
  (data (i32.const 2232) "iso/watches") ;; 11
  (data (i32.const 2248) "[\22structfs-value\22,1,[\22map\22,[[\22path\22,[\22string\22,\22services/network/tcp/ready/wait\22]],[\22tag\22,[\22string\22,\22net\22]]]]]") ;; 109
  (data (i32.const 2360) "iso/server/requests") ;; 19
  (data (i32.const 2384) "services/network/tcp/ready") ;; 26
  (data (i32.const 2416) "services/network/tcp/listeners/0/accept") ;; 39
  (data (i32.const 2456) "services/network/tcp/conns/0/tx") ;; 31
  (data (i32.const 2488) "[\22structfs-value\22,1,[\22string\22,\22ping\22]]") ;; 38
  (data (i32.const 2528) "services/network/tcp/conns/1/rx/100") ;; 35
  (data (i32.const 2568) "services/network/tcp/conns/1/tx") ;; 31
  (data (i32.const 2600) "services/network/tcp/conns/0/shutdown") ;; 37
  (data (i32.const 2640) "[\22structfs-value\22,1,[\22null\22]]") ;; 29
  (data (i32.const 2672) "services/network/tcp/conns/0/ready/read") ;; 39
  (data (i32.const 2712) "services/network/tcp/conns/0/rx/100") ;; 35
  (data (i32.const 2752) "services/network/tcp/conns/1/rx/100") ;; 35
  (data (i32.const 2792) "services/network/tcp/conns/1") ;; 28
  (data (i32.const 2824) "[\22structfs-value\22,1,[\22null\22]]") ;; 29
  (data (i32.const 2856) "services/network/tcp/conns/0/rx/100") ;; 35
  (data (i32.const 2896) "services/network/tcp/conns/0") ;; 28
  (data (i32.const 2928) "services/network/tcp/conns/0/rx/100") ;; 35
  (data (i32.const 2968) "services/network/policy") ;; 23
  (data (i32.const 2992) "services/network/meta/tcp/conns/0/rx/100") ;; 40
  (data (i32.const 3040) "services/network/tcp/conns/9/rx/100") ;; 35
  (data (i32.const 3080) "services/network/tcp/conns/0") ;; 28
  (data (i32.const 3112) "[\22structfs-value\22,1,[\22null\22]]") ;; 29
  (data (i32.const 3144) "secrets") ;; 7
  (data (i32.const 3152) "iso/shutdown/complete") ;; 21
  (data (i32.const 3176) "[\22structfs-value\22,1,[\22map\22,[]]]") ;; 31

  ;; The operations, 24 bytes each: kind, path, path len, data, data len,
  ;; expected status.
  (data (i32.const 3328)
    "\01\00\00\00\00\08\00\00\1b\00\00\00\20\08\00\00\33\00\00\00\00\00\00\00"
    "\01\00\00\00\58\08\00\00\1c\00\00\00\78\08\00\00\3e\00\00\00\00\00\00\00"
    "\01\00\00\00\b8\08\00\00\0b\00\00\00\c8\08\00\00\6d\00\00\00\00\00\00\00"
    "\00\00\00\00\38\09\00\00\13\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\50\09\00\00\1a\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\70\09\00\00\27\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\01\00\00\00\98\09\00\00\1f\00\00\00\b8\09\00\00\26\00\00\00\00\00\00\00"
    "\00\00\00\00\e0\09\00\00\23\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\01\00\00\00\08\0a\00\00\1f\00\00\00\ff\ff\ff\ff\00\00\00\00\00\00\00\00"
    "\01\00\00\00\28\0a\00\00\25\00\00\00\50\0a\00\00\1d\00\00\00\00\00\00\00"
    "\00\00\00\00\70\0a\00\00\27\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\98\0a\00\00\23\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\c0\0a\00\00\23\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\01\00\00\00\e8\0a\00\00\1c\00\00\00\08\0b\00\00\1d\00\00\00\00\00\00\00"
    "\00\00\00\00\28\0b\00\00\23\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\50\0b\00\00\1c\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\70\0b\00\00\23\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\98\0b\00\00\17\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\b0\0b\00\00\28\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00"
    "\00\00\00\00\e0\0b\00\00\23\00\00\00\00\00\00\00\00\00\00\00\01\00\00\00"
    "\01\00\00\00\08\0c\00\00\1c\00\00\00\28\0c\00\00\1d\00\00\00\00\00\00\00"
    "\00\00\00\00\48\0c\00\00\07\00\00\00\00\00\00\00\00\00\00\00\fe\ff\ff\ff"
    "\01\00\00\00\50\0c\00\00\15\00\00\00\68\0c\00\00\1f\00\00\00\00\00\00\00")

  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 84))
    (i32.const 0))

  (func (export "run") (result i32)
    (local $i i32)
    (local $op i32)
    (local $data i32)
    (local $len i32)
    (local $status i32)
    (loop $next
      (local.set $op (i32.add (i32.const 3328) (i32.mul (local.get $i) (i32.const 24))))
      (if (i32.eqz (i32.load (local.get $op)))
        (then
          (local.set $status
            (call $read
              (i32.load offset=4 (local.get $op))
              (i32.load offset=8 (local.get $op))
              (i32.const 1024))))
        (else
          (local.set $data (i32.load offset=12 (local.get $op)))
          (local.set $len (i32.load offset=16 (local.get $op)))
          ;; -1: the last answer's bytes, verbatim.
          (if (i32.eq (local.get $data) (i32.const -1))
            (then
              (local.set $data (i32.load (i32.const 1032)))
              (local.set $len (i32.load (i32.const 1036)))))
          (local.set $status
            (call $write
              (i32.load offset=4 (local.get $op))
              (i32.load offset=8 (local.get $op))
              (local.get $data)
              (local.get $len)
              (i32.const 1024)))))
      (if (i32.ne (local.get $status) (i32.load offset=20 (local.get $op)))
        (then (return (i32.add (local.get $i) (i32.const 1)))))
      ;; Keep each answer for the next operation that echoes it.
      (i64.store (i32.const 1032) (i64.load (i32.const 1024)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $next (i32.lt_u (local.get $i) (i32.const 23))))
    (i32.const 0))
)
