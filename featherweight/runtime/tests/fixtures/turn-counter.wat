;; turn-counter: spec 16's fixture guest (stage 1: turns and transcripts).
;;
;; A turn-driven Block (it exports `turn`, and its manifest declares
;; `turn.unit` "ticks"). Each turn ticks a 64-bit counter up to its budget;
;; the counter is the exported `turn_stamp`. Every tick it writes the
;; counter into page 2, every 16th into page 3, every 256th into page 4 and
;; every 4096th into page 5. Every 1000th tick it reads `iso/random/int`
;; and folds the answer into an FNV-1a hash; every 100th it drains
;; `iso/server/requests/pending` and serves `read count`, `read hash`,
;; `read woke` (the last `woke` it saw that was not `budget`) and
;; `write break {"at": N}` (a breakpoint: the turn at tick N returns 3).
;; Those operations happen at tick counts only, so a continuation turn
;; makes none of its own: turn(a) then turn(b) is turn(a + b).
;;
;; A turn that does not continue the last — the first, one after an idle
;; return, a zero-budget one; told by its own last return, never by
;; `woke` — drains the mailbox before it ticks (the first also reads its
;; arguments). When the count
;; reaches a multiple of 5000 it writes a wake set (`iso/console/ready`,
;; and a deadline `iso/self/args[1]` ms ahead on `iso/time/monotonic`,
;; 10 ms by default) and returns 1. It returns 2 (finished) at the tick
;; count `iso/self/args[0]` names. `iso/self/args[2]`, when given, is a
;; first breakpoint, as if `break {"at": N}` had been written before it
;; started.
;;
;; A zero-budget turn (an interleaved serve turn, spec 16) serves its
;; mailbox and spends nothing: it reaches no breakpoint, and its result does
;; not count as the Block's last return.
;;
;; It tracks the pages it writes itself (page 0, its state, every turn;
;; pages 2 to 5 as it ticks; page 7 when it reads `woke`) in a bitmap at
;; 2700, and exports `written_pages` (spec 16, *Incremental capture and the
;; trusted hint*): the bitmap, copied to 2704, then cleared. The pages
;; replies land in (page 1, and the ret records in page 0) are the host's
;; to count. Variants: `turn-counter-nohint.wat` exports no
;; `written_pages`; `turn-counter-badhint.wat` never reports page 6.
;;
;; Observation is a later stage.
(module
  (import "structfs" "read"
    (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write"
    (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (global $ticks (export "turn_stamp") (mut i64) (i64.const 0))
  (global (export "__stack_pointer") (mut i32) (i32.const 65536))

  ;; State in page 0: 512 hash, 520 limit, 528 breakpoint (-1: none),
  ;; 536 deadline span in ms, 544 the allocation pointer, 2048 the last
  ;; non-budget woke (its length at 2560), 2600 started, 2604 the last
  ;; turn's result.
  (data (i32.const 512) "\25\23\22\84\e4\9c\f2\cb")
  (data (i32.const 528) "\ff\ff\ff\ff\ff\ff\ff\ff")
  (data (i32.const 536) "\0a\00\00\00\00\00\00\00")
  (data (i32.const 544) "\00\00\01\00")

  (data (i32.const 1024) "iso/turn/woke")                 ;; 13
  (data (i32.const 1040) "{\22reason\22:\22budget\22}")   ;; 19
  (data (i32.const 1064) "iso/self/args/0")               ;; 15
  (data (i32.const 1080) "iso/self/args/1")               ;; 15
  (data (i32.const 1096) "iso/random/int")                ;; 14
  (data (i32.const 1112) "iso/server/requests/pending")   ;; 27
  (data (i32.const 1140) "iso/time/monotonic")            ;; 18
  (data (i32.const 1160) "iso/turn/wake")                 ;; 13
  (data (i32.const 1176) "{\22deadline\22:{\22monotonic_ns\22:")  ;; 28
  (data (i32.const 1208)
    "},\22watches\22:[{\22path\22:\22iso/console/ready\22,\22tag\22:\22tty\22}]}") ;; 55
  (data (i32.const 1280) "\22respond_to\22:\22")          ;; 14
  (data (i32.const 1296) "\22path\22:\22")                ;; 8
  (data (i32.const 1312) "\22at\22:")                     ;; 5
  (data (i32.const 1320)
    "{\22present\22:true,\22result\22:\22ok\22,\22value\22:")  ;; 38
  (data (i32.const 1360) "{\22path\22:\22break\22,\22result\22:\22ok\22}")  ;; 30
  (data (i32.const 1392) "{\22present\22:false,\22result\22:\22ok\22}")    ;; 31
  (data (i32.const 1424)
    "{\22serialization\22:\22application/json\22,\22turn\22:{\22unit\22:\22ticks\22,\22quantum\22:1000},\22replay_key\22:\22turn-counter/1\22}") ;; 105
  (data (i32.const 1536) "iso/self/args/2")               ;; 15

  ;; Note that the page whose bit is $bit was written.
  (func $mark (param $bit i32)
    (i32.store8 (i32.const 2700)
      (i32.or (i32.load8_u (i32.const 2700)) (local.get $bit))))

  ;; The pages written since the last call: the bitmap, reported at 2704,
  ;; and the tracking cleared. Page 0 is always reported: the report and
  ;; the tracking live there, so this call writes it.
  (func (export "written_pages") (result i32)
    (i32.store8 (i32.const 2704)
      (i32.or (i32.load8_u (i32.const 2700)) (i32.const 1)))
    (i32.store8 (i32.const 2700) (i32.const 0))
    (i32.const 2704))

  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1424))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 105))
    (i32.const 0))

  ;; Replies land in page 1: reads at 65536, writes at 98304, so a write's
  ;; acknowledgement never overwrites the read being served.
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (i32.load (i32.const 544)))
    (i32.store (i32.const 544)
      (i32.and (i32.add (i32.add (local.get $ptr) (local.get $len)) (i32.const 7))
               (i32.const -8)))
    (local.get $ptr))

  ;; A read: its status; the reply's {ptr, len} at 16.
  (func $rd (param $p i32) (param $n i32) (result i32)
    (i32.store (i32.const 544) (i32.const 65536))
    (call $read (local.get $p) (local.get $n) (i32.const 16)))

  ;; A write: its status; the acknowledgement's {ptr, len} at 24.
  (func $wr (param $p i32) (param $n i32) (param $d i32) (param $dn i32) (result i32)
    (i32.store (i32.const 544) (i32.const 98304))
    (call $write (local.get $p) (local.get $n) (local.get $d) (local.get $dn)
      (i32.const 24)))

  ;; Whether the n bytes at $lit are at $p, inside [$p, $end).
  (func $match (param $p i32) (param $end i32) (param $lit i32) (param $n i32) (result i32)
    (local $i i32)
    (if (i32.gt_u (i32.add (local.get $p) (local.get $n)) (local.get $end))
      (then (return (i32.const 0))))
    (block $no
      (loop $byte
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 1))))
        (br_if $no (i32.ne
          (i32.load8_u (i32.add (local.get $p) (local.get $i)))
          (i32.load8_u (i32.add (local.get $lit) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $byte)))
    (i32.const 0))

  ;; The bytes from $p up to the next quote (or $end).
  (func $quoted (param $p i32) (param $end i32) (result i32)
    (local $i i32)
    (block $done
      (loop $byte
        (br_if $done (i32.ge_u (i32.add (local.get $p) (local.get $i)) (local.get $end)))
        (br_if $done (i32.eq (i32.load8_u (i32.add (local.get $p) (local.get $i)))
                             (i32.const 34)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $byte)))
    (local.get $i))

  ;; The first decimal number at or after $p, before $end.
  (func $parse (param $p i32) (param $end i32) (result i64)
    (local $v i64) (local $c i32)
    (block $found
      (loop $skip
        (if (i32.ge_u (local.get $p) (local.get $end)) (then (return (i64.const 0))))
        (local.set $c (i32.load8_u (local.get $p)))
        (br_if $found (i32.lt_u (i32.sub (local.get $c) (i32.const 48)) (i32.const 10)))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $skip)))
    (block $done
      (loop $digit
        (br_if $done (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $c (i32.sub (i32.load8_u (local.get $p)) (i32.const 48)))
        (br_if $done (i32.ge_u (local.get $c) (i32.const 10)))
        (local.set $v (i64.add (i64.mul (local.get $v) (i64.const 10))
                               (i64.extend_i32_u (local.get $c))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $digit)))
    (local.get $v))

  ;; Write $v in decimal at $dst; its length.
  (func $itoa (param $v i64) (param $dst i32) (result i32)
    (local $u i64) (local $at i32) (local $n i32) (local $neg i32)
    (local.set $u (local.get $v))
    (if (i64.lt_s (local.get $v) (i64.const 0))
      (then (local.set $neg (i32.const 1))
            (local.set $u (i64.sub (i64.const 0) (local.get $v)))))
    (local.set $at (i32.const 632))
    (loop $digit
      (local.set $at (i32.sub (local.get $at) (i32.const 1)))
      (i32.store8 (local.get $at)
        (i32.add (i32.const 48) (i32.wrap_i64 (i64.rem_u (local.get $u) (i64.const 10)))))
      (local.set $u (i64.div_u (local.get $u) (i64.const 10)))
      (br_if $digit (i64.ne (local.get $u) (i64.const 0))))
    (if (local.get $neg)
      (then (local.set $at (i32.sub (local.get $at) (i32.const 1)))
            (i32.store8 (local.get $at) (i32.const 45))))
    (local.set $n (i32.sub (i32.const 632) (local.get $at)))
    (memory.copy (local.get $dst) (local.get $at) (local.get $n))
    (local.get $n))

  ;; Answer a request at $tok with a present value: $v in decimal.
  (func $answer_number (param $tok i32) (param $tn i32) (param $v i64)
    (local $n i32)
    (memory.copy (i32.const 4096) (i32.const 1320) (i32.const 38))
    (local.set $n (call $itoa (local.get $v) (i32.const 4134)))
    (i32.store8 (i32.add (i32.const 4134) (local.get $n)) (i32.const 125))
    (drop (call $wr (local.get $tok) (local.get $tn) (i32.const 4096)
      (i32.add (local.get $n) (i32.const 39)))))

  ;; Serve one request: its path, any `at` it carried, its respond_to.
  (func $serve (param $path i32) (param $pn i32) (param $at i64) (param $tok i32) (param $tn i32)
    (local $c i32) (local $n i32)
    (local.set $c (if (result i32) (local.get $pn)
      (then (i32.load8_u (local.get $path))) (else (i32.const 0))))
    (if (i32.eq (local.get $c) (i32.const 99)) ;; count
      (then (call $answer_number (local.get $tok) (local.get $tn) (global.get $ticks)) (return)))
    (if (i32.eq (local.get $c) (i32.const 104)) ;; hash
      (then (call $answer_number (local.get $tok) (local.get $tn) (i64.load (i32.const 512)))
            (return)))
    (if (i32.eq (local.get $c) (i32.const 98)) ;; break
      (then (i64.store (i32.const 528) (local.get $at))
            (drop (call $wr (local.get $tok) (local.get $tn) (i32.const 1360) (i32.const 30)))
            (return)))
    (local.set $n (i32.load (i32.const 2560)))
    (if (i32.and (i32.eq (local.get $c) (i32.const 119)) (i32.ne (local.get $n) (i32.const 0)))
      (then ;; woke
        (memory.copy (i32.const 4096) (i32.const 1320) (i32.const 38))
        (memory.copy (i32.const 4134) (i32.const 2048) (local.get $n))
        (i32.store8 (i32.add (i32.const 4134) (local.get $n)) (i32.const 125))
        (drop (call $wr (local.get $tok) (local.get $tn) (i32.const 4096)
          (i32.add (local.get $n) (i32.const 39))))
        (return)))
    (drop (call $wr (local.get $tok) (local.get $tn) (i32.const 1392) (i32.const 31))))

  ;; Drain the mailbox and serve every request in it.
  (func $drain
    (local $p i32) (local $end i32) (local $path i32) (local $pn i32) (local $at i64)
    (local $tok i32)
    (if (call $rd (i32.const 1112) (i32.const 27)) (then (return)))
    (local.set $p (i32.load (i32.const 16)))
    (local.set $end (i32.add (local.get $p) (i32.load (i32.const 20))))
    (local.set $at (i64.const -1))
    (block $done
      (loop $scan
        (br_if $done (i32.ge_u (local.get $p) (local.get $end)))
        (if (call $match (local.get $p) (local.get $end) (i32.const 1296) (i32.const 8))
          (then (local.set $path (i32.add (local.get $p) (i32.const 8)))
                (local.set $pn (call $quoted (local.get $path) (local.get $end)))))
        (if (call $match (local.get $p) (local.get $end) (i32.const 1312) (i32.const 5))
          (then (local.set $at (call $parse (i32.add (local.get $p) (i32.const 5))
                                            (local.get $end)))))
        (if (call $match (local.get $p) (local.get $end) (i32.const 1280) (i32.const 14))
          (then (local.set $tok (i32.add (local.get $p) (i32.const 14)))
                (call $serve (local.get $path) (local.get $pn) (local.get $at)
                  (local.get $tok) (call $quoted (local.get $tok) (local.get $end)))
                (local.set $at (i64.const -1))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $scan))))

  ;; Fold `iso/random/int` into the hash.
  (func $random
    (local $p i32) (local $end i32) (local $h i64)
    (if (call $rd (i32.const 1096) (i32.const 14)) (then (return)))
    (local.set $p (i32.load (i32.const 16)))
    (local.set $end (i32.add (local.get $p) (i32.load (i32.const 20))))
    (local.set $h (i64.load (i32.const 512)))
    (block $done
      (loop $byte
        (br_if $done (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $h (i64.mul
          (i64.xor (local.get $h) (i64.load8_u (local.get $p)))
          (i64.const 0x100000001b3)))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $byte)))
    (i64.store (i32.const 512) (local.get $h)))

  ;; Write the wake set: the console, and a deadline the span ahead.
  (func $idle
    (local $now i64) (local $n i32)
    (if (call $rd (i32.const 1140) (i32.const 18))
      (then (local.set $now (i64.const 0)))
      (else (local.set $now (call $parse (i32.load (i32.const 16))
        (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20)))))))
    (memory.copy (i32.const 4096) (i32.const 1176) (i32.const 28))
    (local.set $n (call $itoa
      (i64.add (local.get $now) (i64.mul (i64.load (i32.const 536)) (i64.const 1000000)))
      (i32.const 4124)))
    (memory.copy (i32.add (i32.const 4124) (local.get $n)) (i32.const 1208) (i32.const 55))
    (drop (call $wr (i32.const 1160) (i32.const 13) (i32.const 4096)
      (i32.add (local.get $n) (i32.const 83)))))

  ;; The first non-budget turn: the tick limit, the deadline span and the
  ;; first breakpoint.
  (func $init
    (if (i32.eqz (call $rd (i32.const 1064) (i32.const 15)))
      (then (i64.store (i32.const 520) (call $parse (i32.load (i32.const 16))
        (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20)))))))
    (if (i32.eqz (call $rd (i32.const 1080) (i32.const 15)))
      (then (i64.store (i32.const 536) (call $parse (i32.load (i32.const 16))
        (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20)))))))
    (if (i32.eqz (call $rd (i32.const 1536) (i32.const 15)))
      (then (i64.store (i32.const 528) (call $parse (i32.load (i32.const 16))
        (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20))))))))

  ;; Read `iso/turn/woke`: whether it reads `budget`. Any other woke is
  ;; kept for `read woke`. Reading it is not an operation, so it
  ;; leaves no trace (split invariance compares memory): its reply lands
  ;; in page 7, which is zeroed again, as is its reply record at 32, and
  ;; the allocation pointer is put back.
  (func $continuation (result i32)
    (local $n i32) (local $p i32) (local $budget i32) (local $bump i32)
    (local.set $bump (i32.load (i32.const 544)))
    (i32.store (i32.const 544) (i32.const 458752))
    (if (i32.eqz (call $read (i32.const 1024) (i32.const 13) (i32.const 32)))
      (then
        (local.set $p (i32.load (i32.const 32)))
        (local.set $n (i32.load (i32.const 36)))
        (local.set $budget (call $match (local.get $p) (i32.add (local.get $p) (local.get $n))
          (i32.const 1040) (i32.const 19)))
        (if (i32.eqz (local.get $budget))
          (then (if (i32.le_u (local.get $n) (i32.const 512))
            (then (memory.copy (i32.const 2048) (local.get $p) (local.get $n))
                  (i32.store (i32.const 2560) (local.get $n))))))
        (memory.fill (local.get $p) (i32.const 0) (local.get $n))
        (call $mark (i32.const 128))))
    (i64.store (i32.const 32) (i64.const 0))
    (i32.store (i32.const 544) (local.get $bump))
    (local.get $budget))

  ;; Whether this turn continues the last (spec 16, *Continuation and
  ;; split invariance*), from the Block's own last return, never from
  ;; `woke`: a turn after `running` (0) or `stopped` (3) is one; the first
  ;; turn, one after `idle` (1), and a zero-budget (serve) turn are not.
  (func $continues (param $budget i64) (result i32)
    (local $last i32)
    (if (i32.eqz (i32.load8_u (i32.const 2600))) (then (return (i32.const 0))))
    (if (i64.eqz (local.get $budget)) (then (return (i32.const 0))))
    (local.set $last (i32.load (i32.const 2604)))
    (i32.or (i32.eqz (local.get $last)) (i32.eq (local.get $last) (i32.const 3))))

  (func (export "turn") (param $budget i64) (result i32)
    (local $result i32)
    ;; Every turn writes its state in page 0.
    (call $mark (i32.const 1))
    (local.set $result (call $ticking (local.get $budget)))
    ;; An interleaved (zero-budget) turn's result is not the Block's last
    ;; return: its scheduling state is unchanged.
    (if (i64.ne (local.get $budget) (i64.const 0))
      (then (i32.store (i32.const 2604) (local.get $result))))
    (local.get $result))

  (func $ticking (param $budget i64) (result i32)
    (local $end i64)
    ;; `woke` only feeds `read woke`.
    (drop (call $continuation))
    (if (i32.eqz (call $continues (local.get $budget)))
      (then
        (if (i32.eqz (i32.load8_u (i32.const 2600)))
          (then (call $init) (i32.store8 (i32.const 2600) (i32.const 1))))
        (call $drain)))
    (local.set $end (i64.add (global.get $ticks) (local.get $budget)))
    (loop $tick
      (if (i32.and (i64.ne (local.get $budget) (i64.const 0))
                   (i64.eq (global.get $ticks) (i64.load (i32.const 528))))
        (then (i64.store (i32.const 528) (i64.const -1)) (return (i32.const 3))))
      (if (i64.ge_u (global.get $ticks) (i64.load (i32.const 520)))
        (then (return (i32.const 2))))
      (if (i64.ge_u (global.get $ticks) (local.get $end))
        (then (return (i32.const 0))))
      (global.set $ticks (i64.add (global.get $ticks) (i64.const 1)))
      (i64.store (i32.const 131072) (global.get $ticks))
      (call $mark (i32.const 4))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 16)))
        (then (i64.store (i32.const 196608) (global.get $ticks))
              (call $mark (i32.const 8))))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 256)))
        (then (i64.store (i32.const 262144) (global.get $ticks))
              (call $mark (i32.const 16))))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 4096)))
        (then (i64.store (i32.const 327680) (global.get $ticks))
              (call $mark (i32.const 32))))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 1000)))
        (then (call $random)))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 100)))
        (then (call $drain)))
      (if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 5000)))
        (then (call $idle) (return (i32.const 1))))
      (br $tick))
    (unreachable)))
