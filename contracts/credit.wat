;; Reference credit policy contract. Business rules live here; the generic
;; ledger primitives (entries, balances, supply) are host imports.
;;
;; Calldata: 1-byte opcode followed by big-endian 32-byte words.
;;   1 mint(asset, to, amount)          admin only
;;   2 transfer(asset, to, amount)      from caller
;;   3 burn(asset, from, amount)        admin only
;;   4 set_admin(new_admin)             admin only
;;   5 set_entry(key, value)            admin only
;;
;; The first caller claims admin when no admin entry exists yet.
(module
  (import "env" "caller" (func $caller (param i32) (result i32)))
  (import "env" "ledger_get" (func $ledger_get (param i32 i32) (result i32)))
  (import "env" "ledger_set" (func $ledger_set (param i32 i32) (result i32)))
  (import "env" "ledger_mint" (func $ledger_mint (param i32 i32 i32) (result i32)))
  (import "env" "ledger_burn" (func $ledger_burn (param i32 i32 i32) (result i32)))
  (import "env" "ledger_transfer" (func $ledger_transfer (param i32 i32 i32 i32) (result i32)))
  (import "env" "calldata_at" (func $calldata_at (param i32) (result i32)))

  (memory (export "memory") 1)
  ;; Admin-entry key at 0x00 (nonzero marker). Memory is zero-initialized.
  (data (i32.const 0) "\01")

  ;; Copy calldata[src..src+len] into linear memory at dst.
  (func $copy (param $dst i32) (param $src i32) (param $len i32)
    (local $i i32)
    (block $done
      (loop $loop
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (i32.store8
          (i32.add (local.get $dst) (local.get $i))
          (call $calldata_at (i32.add (local.get $src) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $loop))))

  (func $word_eq (param $a i32) (param $b i32) (result i32)
    (i32.and
      (i32.and
        (i64.eq (i64.load (local.get $a)) (i64.load (local.get $b)))
        (i64.eq (i64.load offset=8 (local.get $a)) (i64.load offset=8 (local.get $b))))
      (i32.and
        (i64.eq (i64.load offset=16 (local.get $a)) (i64.load offset=16 (local.get $b)))
        (i64.eq (i64.load offset=24 (local.get $a)) (i64.load offset=24 (local.get $b))))))

  (func $word_is_zero (param $a i32) (result i32)
    (i32.and
      (i32.and
        (i64.eqz (i64.load (local.get $a)))
        (i64.eqz (i64.load offset=8 (local.get $a))))
      (i32.and
        (i64.eqz (i64.load offset=16 (local.get $a)))
        (i64.eqz (i64.load offset=24 (local.get $a))))))

  (func $load_caller
    (if (i32.ne (call $caller (i32.const 0x40)) (i32.const 0))
      (then unreachable)))

  (func $require_admin
    (local $found i32)
    (call $load_caller)
    (local.set $found (call $ledger_get (i32.const 0) (i32.const 0x20)))
    (if (i32.eq (local.get $found) (i32.const 0))
      (then
        (if (i32.ne (call $ledger_set (i32.const 0) (i32.const 0x40)) (i32.const 0))
          (then unreachable))
        (return)))
    (if (i32.ne (local.get $found) (i32.const 1))
      (then unreachable))
    (if (i32.eqz (call $word_eq (i32.const 0x20) (i32.const 0x40)))
      (then unreachable)))

  (func (export "call") (result i32)
    (local $op i32)
    (local.set $op (call $calldata_at (i32.const 0)))

    ;; mint(asset, to, amount)
    (if (i32.eq (local.get $op) (i32.const 1))
      (then
        (call $require_admin)
        (call $copy (i32.const 0x60) (i32.const 1) (i32.const 32))
        (call $copy (i32.const 0x80) (i32.const 33) (i32.const 32))
        (call $copy (i32.const 0xA0) (i32.const 65) (i32.const 32))
        (if (i32.ne (call $ledger_mint (i32.const 0x60) (i32.const 0x80) (i32.const 0xA0)) (i32.const 0))
          (then unreachable))
        (return (i32.const 0))))

    ;; transfer(asset, to, amount) from caller
    (if (i32.eq (local.get $op) (i32.const 2))
      (then
        (call $load_caller)
        (call $copy (i32.const 0x60) (i32.const 1) (i32.const 32))
        (call $copy (i32.const 0x80) (i32.const 33) (i32.const 32))
        (call $copy (i32.const 0xA0) (i32.const 65) (i32.const 32))
        (if (i32.ne (call $ledger_transfer (i32.const 0x60) (i32.const 0x40) (i32.const 0x80) (i32.const 0xA0)) (i32.const 0))
          (then unreachable))
        (return (i32.const 0))))

    ;; burn(asset, from, amount)
    (if (i32.eq (local.get $op) (i32.const 3))
      (then
        (call $require_admin)
        (call $copy (i32.const 0x60) (i32.const 1) (i32.const 32))
        (call $copy (i32.const 0x80) (i32.const 33) (i32.const 32))
        (call $copy (i32.const 0xA0) (i32.const 65) (i32.const 32))
        (if (i32.ne (call $ledger_burn (i32.const 0x60) (i32.const 0x80) (i32.const 0xA0)) (i32.const 0))
          (then unreachable))
        (return (i32.const 0))))

    ;; set_admin(new_admin)
    (if (i32.eq (local.get $op) (i32.const 4))
      (then
        (call $require_admin)
        (call $copy (i32.const 0x60) (i32.const 1) (i32.const 32))
        (if (call $word_is_zero (i32.const 0x60)) (then unreachable))
        (if (i32.ne (call $ledger_set (i32.const 0) (i32.const 0x60)) (i32.const 0))
          (then unreachable))
        (return (i32.const 0))))

    ;; set_entry(key, value)
    (if (i32.eq (local.get $op) (i32.const 5))
      (then
        (call $require_admin)
        (call $copy (i32.const 0x60) (i32.const 1) (i32.const 32))
        (call $copy (i32.const 0x80) (i32.const 33) (i32.const 32))
        (if (i32.ne (call $ledger_set (i32.const 0x60) (i32.const 0x80)) (i32.const 0))
          (then unreachable))
        (return (i32.const 0))))

    (unreachable)))
