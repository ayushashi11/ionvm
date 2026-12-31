# IonVM Bytecode Specification

> **Specification Version:** 2.1  
> **Total Opcodes:** 163 (`0` through `162`)  
> **Dispatch Mechanism:** Direct Tail-Call Dispatch Table (`DISPATCH_TABLE: [HandlerFn; OPCODE_COUNT]`)

---

## 1. Virtual Machine Architecture

- **Execution Model:** Register-based virtual machine with per-frame registers (`r0..rN`) and arguments (`arg0..argM`).
- **Concurrency Model:** Multi-threaded work-stealing actor scheduler (`Scheduler` + worker pool) with thread-safe `Arc<RwLock<T>>` objects and non-blocking cross-process message mailboxes.
- **Dual-Tier Execution:**
  1. **Tier 1 (Bytecode Interpreter):** Direct tail-call dispatch loop (`DISPATCH_TABLE`) executing instruction handlers without call stack growth.
  2. **Tier 2 (LLVM JIT Compiler):** Functions exceeding hotness thresholds are JIT-compiled with LLVM (Inkwell) using `-O3`, loop-vectorization, and SLP vectorization.
- **Typed Primitive Arrays:** Direct unboxed contiguous vectors for `IntArray` (`Vec<i64>`) and `FloatArray` (`Vec<f64>`) alongside dynamic `Array` (`Vec<Value>`).

---

## 2. Operand Types

Every instruction consists of an `Opcode` and zero or more operands (`OperandType`):
- `Register(usize)`: Register index `r0..r63`.
- `Argument(usize)`: Argument index `arg0..arg15`.
- `Constant(Value)`: Literal constant value.
- `Offset(i64)`: Relative PC jump offset (signed).
- `Property(String)`: Named object property key.
- `Function(String)`: Function identifier.
- `Pattern(Pattern)`: Pattern matching specification.
- `PayloadKeyList(Vec<String>)`: Enum payload property bindings.
- `JumpTable(Vec<JumpCase>)`: Enum tag switch jump table (`[(tag, offset), ...]`).
- `Type(Ty)`: A type, for `cast` (see section 5).

---

## 3. Complete Instruction Set Architecture (ISA)

### 3.1 Core Scalar & Actor Operations (`0..32`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 0 | `load_const` | `LoadConst src, dst` | Copies constant, argument, or register into destination register. |
| 1 | `add` | `Add a, b, dst` | Generic addition / string concatenation. |
| 2 | `sub` | `Sub a, b, dst` | Generic subtraction. |
| 3 | `mul` | `Mul a, b, dst` | Generic multiplication. |
| 4 | `div` | `Div a, b, dst` | Generic division. Dividing an int by zero ends the process. |
| 5 | `rem` | `Rem a, b, dst` | Generic remainder / modulo. An int remainder by zero ends the process. |
| 6 | `neg` | `Neg a, dst` | Generic numerical negation. |
| 7 | `jump` | `Jump off` | Unconditional relative jump (`pc += off`). |
| 8 | `jump_true` | `JumpTrue cond, off` | Jump if `cond` is truthy. |
| 9 | `jump_false` | `JumpFalse cond, off` | Jump if `cond` is falsy. |
| 10 | `call` | `Call fn, off, args..., dst` | Calls bytecode function or FFI native routine (supports direct returns, callbacks, and cooperative polling). |
| 11 | `ret` | `Ret val` | Returns value to caller frame. |
| 12 | `eq` | `Eq a, b, dst` | Equality check (`a == b`). |
| 13 | `lt` | `Lt a, b, dst` | Less-than check (`a < b`). |
| 14 | `gt` | `Gt a, b, dst` | Greater-than check (`a > b`). |
| 15 | `le` | `Le a, b, dst` | Less-than-or-equal check (`a <= b`). |
| 16 | `ge` | `Ge a, b, dst` | Greater-than-or-equal check (`a >= b`). |
| 17 | `neq` | `Neq a, b, dst` | Inequality check (`a != b`). |
| 18 | `match` | `Match val, [(pat, off)...], [default_off]` | Pattern matching engine: evaluates patterns, commits variable register bindings, and branches. Supports literals, wildcards, ranges (`IntRange`/`FloatRange`), and array decomposition (`Array`/`IntArray`/`FloatArray` with head, middle, tail, and `bindlist` slices). |
| 19 | `and_` / `and` | `And a, b, dst` | Logical/bitwise AND. |
| 20 | `or_` / `or` | `Or a, b, dst` | Logical/bitwise OR. |
| 21 | `xor` | `Xor a, b, dst` | Logical/bitwise XOR. |
| 22 | `not` | `Not a, dst` | Logical/bitwise NOT. |
| 23 | `get_prop` | `GetProp obj, key, dst` | Reads property `key` from object (prototype-aware). |
| 24 | `set_prop` | `SetProp obj, key, val` | Sets property `key` on object. |
| 25 | `get_index` | `GetIndex obj, idx, dst` | Reads indexed property/element from object or array. |
| 26 | `new_object` | `NewObject dst` | Allocates a new empty `Object`. |
| 27 | `make_closure` | `MakeClosure fn, dst` | Instantiates closure binding current environment. |
| 28 | `send` | `Send pid, msg` | Asynchronously enqueues message into target process mailbox. |
| 29 | `receive` | `Receive dst` | Suspends execution until message arrives; pops into `dst`. |
| 30 | `spawn` | `Spawn fn, off, args..., dst`| Spawns concurrent actor process; returns PID. |
| 31 | `swap` | `Swap r1, r2` | Swaps contents of two registers. |
| 32 | `nop` | `Nop` | No-operation. |

`add`, `sub`, `mul`, `div` and `rem` also work item by item on arrays of ints or floats. A single number on either side goes with every item, and floats win over ints as they do for single numbers. Two arrays of different lengths, or an int item divided by zero, end the process. The vector instructions (`v_add_i` and the rest) follow the same rules.

### 3.2 Specialized Integer & Float Arithmetic (`33..48`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 33 | `I_add_RRR` | `IAddRRR r1, r2, dst` | Fast integer register addition (`i64 + i64`). |
| 34 | `I_sub_RRR` | `ISubRRR r1, r2, dst` | Fast integer register subtraction (`i64 - i64`). |
| 35 | `I_mul_RRR` | `IMulRRR r1, r2, dst` | Fast integer register multiplication (`i64 * i64`). |
| 36 | `I_div_RCR` | `IDivRCR r1, const, dst`| Fast integer division by constant (`i64 / c`). |
| 37 | `I_rem_RCR` | `IRemRCR r1, const, dst`| Fast integer modulo by constant (`i64 % c`). |
| 38 | `I_eq_RRR` | `IEqRRR r1, r2, dst` | Fast integer equality comparison. |
| 39 | `I_lt_RRR` | `ILtRRR r1, r2, dst` | Fast integer less-than comparison. |
| 40 | `I_gt_RRR` | `IGtRRR r1, r2, dst` | Fast integer greater-than comparison. |
| 41 | `I_gt_RCR` | `IGtRCR r1, const, dst` | Fast integer greater-than constant comparison. |
| 42 | `F_add_RRR` | `FAddRRR r1, r2, dst` | Fast float register addition (`f64 + f64`). |
| 43 | `F_sub_RRR` | `FSubRRR r1, r2, dst` | Fast float register subtraction (`f64 - f64`). |
| 44 | `F_mul_RRR` | `FMulRRR r1, r2, dst` | Fast float register multiplication (`f64 * f64`). |
| 45 | `F_div_RRR` | `FDivRRR r1, r2, dst` | Fast float register division (`f64 / f64`). |
| 46 | `I_jump_true_R` | `IJumpTrueR r, off` | Direct branch if integer register != 0. |
| 47 | `I_jump_false_R`| `IJumpFalseR r, off` | Direct branch if integer register == 0. |
| 48 | `A_get_index_AR`| `AGetIndexAR arg, r_idx, dst` | Direct argument array indexing without dynamic dispatch. |

### 3.3 Fused Compare & Branch (`49..56`)
Fused comparison and branch instructions eliminate intermediate boolean register writes and branch evaluation overhead:
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 49 | `I_gt_jmp_RR` | `IGtJmpRR r1, r2, off` | Jump if integer `r1 > r2`. |
| 50 | `I_gt_jmp_RC` | `IGtJmpRC r1, const, off` | Jump if integer `r1 > const`. |
| 51 | `I_lt_jmp_RR` | `ILtJmpRR r1, r2, off` | Jump if integer `r1 < r2`. |
| 52 | `I_lt_jmp_RC` | `ILtJmpRC r1, const, off` | Jump if integer `r1 < const`. |
| 53 | `I_eq_jmp_RR` | `IEqJmpRR r1, r2, off` | Jump if integer `r1 == r2`. |
| 54 | `I_eq_jmp_RC` | `IEqJmpRC r1, const, off` | Jump if integer `r1 == const`. |
| 55 | `F_gt_jmp_RR` | `FGtJmpRR r1, r2, off` | Jump if float `r1 > r2`. |
| 56 | `F_lt_jmp_RR` | `FLtJmpRR r1, r2, off` | Jump if float `r1 < r2`. |

### 3.4 SIMD, String & Formatting Operations (`57..62, 86..88, 128..129`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 57 | `S_concat_RRR` | `SConcatRRR s1, s2, dst` | Concatenates two strings into `dst`. |
| 58 | `S_slice_RRR` | `SSliceRRR str, start, dst` | Substring slice from `start` to end. |
| 59 | `S_slice_RRRR` | `SSliceRRRR str, start, len, dst` | Substring slice of length `len`. |
| 60 | `S_eq_RRR` | `SEqRRR s1, s2, dst` | Fast AVX2/SSE string equality check. |
| 61 | `S_find_RRR` | `SFindRRR haystack, needle, dst` | Substring search; returns byte index or -1. |
| 62 | `S_to_int_RR` | `SToIntRR str, dst` | Fast ASCII string to integer conversion. |
| 86 | `S_upper_RR` | `SUpperRR str, dst` | SIMD ASCII uppercase transformation. |
| 87 | `S_lower_RR` | `SLowerRR str, dst` | SIMD ASCII lowercase transformation. |
| 88 | `S_count_byte_RRR` | `SCountByteRRR str, byte, dst` | Fast SIMD byte occurrence counting. |
| 128 | `format_value` | `FormatValue val, [spec,] dst` | Formats a value according to a standard format specifier (`.2f`, `x`, `X`, `b`, `o`, `d`, `05d`, `>10`, `<10`, `^10`, `,`, `_`, `+`, `.1%`) into a string. |
| 129 | `build_string` | `BuildString parts..., dst` | Single-pass $N$-ary string builder. Pre-calculates combined length, allocates once, and concatenates without intermediate copies. Accepts multiple operands or `RegisterList`. |

### 3.5 Enum & Tagged Pattern Matching (`63..69`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 63 | `E_make_enum` | `EMakeEnum tag, payloads..., dst` | Creates an enum instance with integer tag. |
| 64 | `E_get_tag_RR` | `EGetTagRR enum, dst` | Extracts the integer tag from an enum. |
| 65 | `E_get_payload_RRC` | `EGetPayloadRRC enum, idx, dst` | Extracts payload by numeric index. |
| 66 | `E_get_payload_RR_multi` | `EGetPayloadRRMulti enum, keys, dst` | Unpacks multiple named enum properties. |
| 67 | `E_tag_jmp_RC` | `ETagJmpRC enum, tag, off` | Jump if enum tag matches `tag`. |
| 68 | `E_tag_switch` | `ETagSwitch enum, table` | Jump table dispatch on enum tag. |
| 69 | `A_match_fast` | `AMatchFast enum, table` | Optimized fast pattern matcher. |

### 3.6 Array Primitives (`70..76, 108..109`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 70 | `new_array` | `NewArray len, dst` | Allocates a dynamic `Value::Array`. |
| 71 | `new_int_array` | `NewIntArray len, dst` | Allocates unboxed `Value::IntArray` (`Vec<i64>`). |
| 72 | `new_float_array` | `NewFloatArray len, dst` | Allocates unboxed `Value::FloatArray` (`Vec<f64>`). |
| 73 | `array_len` | `ArrayLen arr, dst` | Retrieves array length. |
| 74 | `array_push` | `ArrayPush arr, val` | Appends element to array. |
| 75 | `array_get` | `ArrayGet arr, idx, dst` | Generic array access (polymorphic across array types). |
| 76 | `array_set` | `ArraySet arr, idx, val` | Writes element at index. |
| 108 | `I_array_get` | `IArrayGet int_arr, idx, dst` | **Dedicated IntArray Accessor:** Loads direct `i64` from `IntArray` without type checks or dynamic dispatch. In LLVM JIT, translates to raw pointer GEP + load. |
| 109 | `F_array_get` | `FArrayGet flt_arr, idx, dst` | **Dedicated FloatArray Accessor:** Loads direct `f64` from `FloatArray` without type checks or dynamic dispatch. In LLVM JIT, translates to raw pointer GEP + load. |

### 3.7 Vector SIMD Operations (`77..85, 92..107`)
Hardware-accelerated vector instructions operating over 256-bit and 512-bit vector lanes:
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 77 | `V_add_F` | `VAddF v1, v2, dst` | SIMD float vector addition (`v1 + v2`). |
| 78 | `V_sub_F` | `VSubF v1, v2, dst` | SIMD float vector subtraction (`v1 - v2`). |
| 79 | `V_mul_F` | `VMulF v1, v2, dst` | SIMD float vector multiplication (`v1 * v2`). |
| 80 | `V_dot_F` | `VDotF v1, v2, dst` | SIMD float vector dot product (`sum(v1[i] * v2[i])`). |
| 81 | `V_add_I` | `VAddI v1, v2, dst` | SIMD integer vector addition. |
| 82 | `V_sub_I` | `VSubI v1, v2, dst` | SIMD integer vector subtraction. |
| 83 | `V_mul_I` | `VMulI v1, v2, dst` | SIMD integer vector multiplication. |
| 84 | `VSumI` | `VSumI vec, dst` | SIMD horizontal sum of integer vector elements. |
| 85 | `VSumF` | `VSumF vec, dst` | SIMD horizontal sum of float vector elements. |
| 92 | `V_iota_I` | `VIotaI start, count, dst` | Generates contiguous integer range vector `[start..start+count]`. |
| 93 | `V_splat_I` | `VSplatI val, count, dst` | Broadcasts integer scalar across vector lanes. |
| 94 | `V_splat_F` | `VSplatF val, count, dst` | Broadcasts float scalar across vector lanes. |
| 95 | `V_add_IC` | `VAddIC vec, const, dst` | Adds integer scalar constant to all vector elements. |
| 96 | `V_sub_IC` | `VSubIC vec, const, dst` | Subtracts integer scalar constant from all elements. |
| 97 | `V_mul_IC` | `VMulIC vec, const, dst` | Multiplies all elements by integer scalar constant. |
| 98 | `V_div_IC` | `VDivIC vec, const, dst` | Divides all elements by integer scalar constant. |
| 99 | `V_rem_IC` | `VRemIC vec, const, dst` | Modulo of all elements by integer scalar constant. |
| 100 | `V_div_I` | `VDivI v1, v2, dst` | Vector element-wise integer division. |
| 101 | `V_rem_I` | `VRemI v1, v2, dst` | Vector element-wise integer remainder. |
| 102 | `V_div_F` | `VDivF v1, v2, dst` | Vector element-wise float division. |
| 103 | `V_gather_I` | `VGatherI arr, indices, dst` | Vector gather indexing: `dst[i] = arr[indices[i]]`. |
| 104 | `V_cmp_eq_I` | `VCmpEqI v1, v2, dst` | Vector element-wise equality comparison. |
| 105 | `V_cmp_gt_I` | `VCmpGtI v1, v2, dst` | Vector element-wise greater-than comparison. |
| 106 | `V_cmp_lt_I` | `VCmpLtI v1, v2, dst` | Vector element-wise less-than comparison. |
| 107 | `V_filter_I` | `VFilterI vec, mask, dst` | Filters vector elements matching boolean mask. |

### 3.8 JIT & Execution Special (`89..91`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 89 | `I_add_RCR` | `IAddRCR r, const, dst` | Add constant to integer register (`r + c`). |
| 90 | `call_jit` | `CallJit fn_idx, args...` | Transfers execution directly to LLVM JIT native function pointer. |
| 91 | `V_munch_range` | `VMunchRange start, end, dst` | AVX-512 accelerated vectorized range computation. |

### 3.9 String Interpolation & Formatting (`128..129`)
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 128 | `format_value` | `FormatValue val, spec, dst` | Formats a `Value` with specifier string `[[fill]align][sign][#][0][width][,\|_][.prec][type]`. Supported types: `c` (integer as unicode char), `d` (decimal), `x`/`X` (hex), `b` (binary), `o` (octal), `f` (fixed-point float), `e`/`E` (scientific), `%` (percentage). |
| 129 | `build_string` | `BuildString pieces..., dst` | Concatenates variable operands (`Constant`, `Register`, `RegisterList`) into a single string. |

---

## 4. Binary Codec (`vmm/src/bytecode/serde.rs`)

### 4.1 Header & Function Table
The bytecode file format is self-describing and supports forward/backward compatibility:
```
[u64: Function Count]
  For each function:
    [String: Function Name]
    [u64: Instruction Count]
      For each instruction:
        [String: Opcode Mnemonic]
        [u64: Operand Count]
        [For each operand: Serialized OperandType]
    [u64: Register Count]
    [u64: Argument Count]
    [String: Function Type ("Regular" | "Native" | "Ffi")]
    [String: Data Tag ("Regular")]
    [u64: Reference Count]
[String: Entry Point Name]
```

### 4.2 Operand Serialization Formats
- `String`: `[u64: length in bytes] [bytes...]`
- `Int`: `[i64 little-endian]`
- `Float`: `[f64 little-endian]`
- `Bool`: `[u8: 0 or 1]`
- `Register`: `[u8 tag: "register"] [u64: reg index]`
- `Argument`: `[u8 tag: "argument"] [u64: arg index]`
- `Offset`: `[u8 tag: "offset"] [i64: jump offset]`
- `JumpTable`: `[u8 tag: "jump_table"] [u64: case count] [(i64 tag, i64 offset)...]`
- `Pattern`: `[u8 tag: "pattern"] [Serialized Pattern]`

### 4.3 Pattern Serialization Formats
- `wildcard`: `[tag: "wildcard"]`
- `literal`: `[tag: "literal"] [Serialized Value]`
- `bind`: `[tag: "bind"] [u64: reg index]`
- `int_range`: `[tag: "int_range"] [bool has_start, opt i64] [bool has_end, opt i64] [bool inclusive]`
- `float_range`: `[tag: "float_range"] [bool has_start, opt f64] [bool has_end, opt f64] [bool inclusive]`
- `array_pat` / `int_array_pat` / `float_array_pat`:
  `[tag] [u64: segment count] [For each segment: ListSegment]`
  - Segment `elem`: `[tag: "elem"] [Pattern]`
  - Segment `elems`: `[tag: "elems"] [u64: count] [Pattern...]`
  - Segment `bind_list`: `[tag: "bind_list"] [u64: reg index]`
  - Segment `wildcard_list`: `[tag: "wildcard_list"]`

---

## 5. Typed Files

A compiler can write types into a file. The VM then checks the whole file before it runs any of it (`vmm/src/bytecode/verify.rs`), and refuses it with a message that names the function and instruction at fault. A file without types loads and runs as it always did, unchecked.

### 5.1 Format
1. The 8 bytes `IonVMbc\0`. No untyped file can start with them: read as a function count, they are far over the limit.
2. `u64` format version, now `3`. The VM refuses any other version. Raise it when the format or the meaning of an instruction changes.
3. The same contents as an untyped file (section 4).
4. `u64` layout count, then each layout: name, `struct` or `enum`, `u64` member count, members. A struct member is a field name and its type. An enum member is a variant name, a `u64` count and its payload types.
5. For each function, in order: a `bool` that says if it has types, then its parameter types, result type, `this` type, and one type per register. Lists start with a `u64` count. Bytecode functions must have types, and native functions must not.

### 5.2 Types
| Type | In the file | Holds |
|---|---|---|
| any | `any` | Any value. Native functions take and return it. |
| nil, int, float, bool, text | `nil` `int` `float` `bool` `text` | One kind of value. |
| [any] | `array` | A general array or a tuple. The VM doesn't record what its items are, so an item read from it is `any`. |
| [int], [float] | `int_array` `float_array` | An unboxed array. |
| shared [int], shared [float] | `shared_ints` `shared_floats` | An array of numbers that several processes can read and change. |
| struct or enum | `named`, `u64` layout number | An instance of that layout. |
| function | `fn`, parameter types, result type | A function value with exactly those types. |

### 5.3 What the checker proves
- Each instruction gets operands of the types it needs, and each result fits the register it goes into. A register has one type for the whole function.
- A register with a type is written before it is read, on every path. An `any` register starts as nil.
- Jumps stay inside the function, and code never runs off its end.
- Calls by name reach a function that exists, with the right arguments.
- A struct is made with all its fields, and an enum with the payload of its variant.
- Only the instructions with a rule in `verify::step` appear. The optimizer runs later and may use the rest.

A value that can't be proved to have a type isn't a reason to refuse a file: the code keeps it in an `any` register and uses `cast` where it needs the type.

### 5.4 What is checked while the program runs
These end the process with an error:
- dividing an int by zero, with `/` or `%` (in files without types too)
- a `cast` that finds another type
- a call or spawn through a value, when the arguments or `this` don't fit the function
- storing a value of another type in a struct field, through a value the checker knows nothing about
- reading or writing an array at an index that is outside it, or that isn't an int
- putting an item of another kind in an array of numbers, by index or with `push`
- writing a field that the struct doesn't declare. One object can still get its own version of a method.
- changing a type object. Types are locked once the program has loaded.

### 5.5 Instructions
| Opcode | Mnemonic | Format | Description |
|---|---|---|---|
| 160 | `cast` | `Cast val, type, dst` | Copies `val` to `dst` if it has the type, or ends the process. |
| 161 | `new_struct` | `NewStruct name, [regs], dst` | Makes a struct from the registers, in field order. |
| 162 | `trap` | `Trap message` | Ends the process with a message. |
| 163 | `share` | `Share arr, type, dst` | Copies an array into a new shared array. `type` is `int` or `float`, and every item must have it. |

### 5.6 What processes share
A value that is sent, or given to a spawned process, is copied with everything in it. The copy keeps its shape: two references to one object are still two references to one object, and cycles stay cycles. In a file without types, an array constant is still one array for all processes. What isn't copied can't change (type objects and functions without captured values) or is a shared array.

A shared array has a fixed length and holds only ints or only floats. Every process that gets it sees the same items. Each read and write of an item is one atomic step, and all processes agree on one order of these steps. Its methods are:
- `add(i, n)` adds to an item and gives the old value
- `swap_if(i, expected, new)` stores `new` if the item is still `expected`, and gives whether it did. Floats are compared bit by bit.
- `get(i)` gives an option, and `length` the number of items
