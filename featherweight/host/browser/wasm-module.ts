// What a checkpoint needs to know of a module
// (isotope/spec/16-turns-and-checkpoints.md, *Checkpointable modules*),
// read from its binary: a browser cannot reflect a global's type or
// mutability, nor see a global the module does not export, nor its code.
//
// The module is judged as the native runtime judges it
// (featherweight-runtime's `core_wasm/checkpointable.rs`), with its
// messages: one memory, exported as `memory`; every mutable global
// exported, none a reference; no table imported or exported; no
// instruction that changes a table (`table.set`, `table.grow`,
// `table.fill`, `table.copy`, `table.init`, `elem.drop`); no `data.drop`;
// and a start function that reaches no import and makes no indirect call.
// The code is walked operator by operator (`Operators`): every immediate
// of the core instruction set and of the bulk-memory, reference-type,
// SIMD, threads, tail-call, typed-function-reference and exception
// proposals is decoded, so a byte inside an immediate is never read as an
// opcode. An opcode it does not know (the GC proposal's, say) makes the
// module not checkpointable, as code that does not parse.

/// A global's value type, as a checkpoint tags it (`ref` for a reference
/// type, which a checkpoint cannot hold).
export type GlobalType = "i32" | "i64" | "f32" | "f64" | "v128" | "ref";

/// One mutable global the module exports.
export interface ExportedGlobal {
  name: string;
  type: GlobalType;
}

/// What a checkpoint needs of a module: its exported mutable globals, and
/// why it is not checkpointable, if it is not.
export interface ModuleShape {
  globals: ExportedGlobal[];
  reason?: string;
}

class Malformed extends Error {}

class Reader {
  at: number;
  readonly end: number;
  private readonly bytes: Uint8Array;

  constructor(bytes: Uint8Array, at = 0, end = bytes.length) {
    this.bytes = bytes;
    this.at = at;
    this.end = end;
  }

  done(): boolean {
    return this.at >= this.end;
  }

  peek(): number {
    const byte = this.bytes[this.at];
    if (byte === undefined || this.at >= this.end) throw new Malformed("unexpected end");
    return byte;
  }

  byte(): number {
    const byte = this.peek();
    this.at += 1;
    return byte;
  }

  u32(): number {
    let result = 0;
    let shift = 0;
    for (;;) {
      const byte = this.byte();
      result += (byte & 0x7f) * 2 ** shift;
      if ((byte & 0x80) === 0) return result;
      shift += 7;
      if (shift > 35) throw new Malformed("a malformed LEB128");
    }
  }

  /// Skip a LEB128 of any width (signed or unsigned).
  leb(): void {
    for (let i = 0; (this.byte() & 0x80) !== 0; i += 1) {
      if (i > 10) throw new Malformed("a malformed LEB128");
    }
  }

  skip(n: number): void {
    this.at += n;
    if (this.at > this.end) throw new Malformed("unexpected end");
  }

  name(): string {
    const n = this.u32();
    const text = new TextDecoder().decode(this.bytes.subarray(this.at, this.at + n));
    this.skip(n);
    return text;
  }
}

/// A value type, read (`ref` for every reference type).
function valueType(reader: Reader): GlobalType {
  const code = reader.byte();
  switch (code) {
    case 0x7f:
      return "i32";
    case 0x7e:
      return "i64";
    case 0x7d:
      return "f32";
    case 0x7c:
      return "f64";
    case 0x7b:
      return "v128";
    case 0x63:
    case 0x64:
      // (ref null? heaptype)
      reader.leb();
      return "ref";
    default:
      if (code >= 0x69 && code <= 0x74) return "ref";
      throw new Malformed(`an unknown value type 0x${code.toString(16)}`);
  }
}

/// Skip a table's or a memory's limits.
function limits(reader: Reader): void {
  const flags = reader.byte();
  reader.leb();
  if ((flags & 0x01) !== 0) reader.leb();
}

/// Skip a block type: empty, a value type, or a type index (s33).
function blockType(reader: Reader): void {
  const code = reader.peek();
  if (code === 0x40) reader.byte();
  else if ((code >= 0x7b && code <= 0x7f) || (code >= 0x69 && code <= 0x74) || code === 0x63 || code === 0x64) {
    valueType(reader);
  } else reader.leb();
}

/// Skip a memory argument: its alignment (bit 6 names a memory index
/// after it) and its offset.
function memarg(reader: Reader): void {
  const align = reader.u32();
  if ((align & 0x40) !== 0) reader.u32();
  reader.leb();
}

/// What walking one function's code found.
interface Code {
  callees: Set<number>;
  indirect: boolean;
}

/// Why `op` makes a module not checkpointable, as natively worded.
const TABLE_CHANGE =
  "it has an instruction that changes a table (table.set, table.grow, table.fill, table.copy, table.init or elem.drop)";
const DATA_DROP = "it has a data.drop, whose dropped-segment state cannot be read";

class Refused extends Error {}

/// Walk one function body's operators to its end, noting its direct
/// callees and whether it calls indirectly; refuse a table change or a
/// `data.drop`.
function walk(reader: Reader): Code {
  const code: Code = { callees: new Set(), indirect: false };
  const locals = reader.u32();
  for (let i = 0; i < locals; i += 1) {
    reader.u32();
    valueType(reader);
  }
  while (!reader.done()) {
    const op = reader.byte();
    switch (op) {
      case 0x02:
      case 0x03:
      case 0x04:
      case 0x06:
        blockType(reader);
        break;
      case 0x07:
      case 0x08:
      case 0x09:
      case 0x0c:
      case 0x0d:
      case 0x18:
      case 0x20:
      case 0x21:
      case 0x22:
      case 0x23:
      case 0x24:
      case 0x25:
      case 0x3f:
      case 0x40:
      case 0xd2:
      case 0xd5:
      case 0xd6:
        reader.u32();
        break;
      case 0x0e: {
        const n = reader.u32();
        for (let i = 0; i <= n; i += 1) reader.u32();
        break;
      }
      case 0x10:
      case 0x12:
        code.callees.add(reader.u32());
        break;
      case 0x11:
      case 0x13:
        reader.u32();
        reader.u32();
        code.indirect = true;
        break;
      case 0x14:
      case 0x15:
        reader.u32();
        code.indirect = true;
        break;
      case 0x1c: {
        const n = reader.u32();
        for (let i = 0; i < n; i += 1) valueType(reader);
        break;
      }
      case 0x1f: {
        // try_table: a block type and its catch clauses.
        blockType(reader);
        const n = reader.u32();
        for (let i = 0; i < n; i += 1) {
          const kind = reader.byte();
          if (kind === 0x00 || kind === 0x01) reader.u32();
          reader.u32();
        }
        break;
      }
      case 0x26:
        throw new Refused(TABLE_CHANGE);
      case 0x41:
      case 0x42:
      case 0xd0:
        reader.leb();
        break;
      case 0x43:
        reader.skip(4);
        break;
      case 0x44:
        reader.skip(8);
        break;
      case 0xfc:
        prefixedFc(reader);
        break;
      case 0xfd:
        prefixedFd(reader);
        break;
      case 0xfe: {
        const sub = reader.u32();
        if (sub === 0x03) reader.byte();
        else memarg(reader);
        break;
      }
      default:
        if (op >= 0x28 && op <= 0x3e) memarg(reader);
        else if (
          op === 0x00 ||
          op === 0x01 ||
          op === 0x05 ||
          op === 0x0a ||
          op === 0x0b ||
          op === 0x0f ||
          op === 0x19 ||
          op === 0x1a ||
          op === 0x1b ||
          (op >= 0x45 && op <= 0xc4) ||
          op === 0xd1 ||
          op === 0xd3 ||
          op === 0xd4
        ) {
          // No immediates.
        } else throw new Malformed(`an unknown opcode 0x${op.toString(16)}`);
    }
  }
  return code;
}

/// The 0xFC prefix: saturating truncations, bulk memory, table operations.
function prefixedFc(reader: Reader): void {
  const sub = reader.u32();
  if (sub <= 7) return;
  switch (sub) {
    case 8:
      reader.u32();
      reader.u32();
      return;
    case 9:
      throw new Refused(DATA_DROP);
    case 10:
      reader.u32();
      reader.u32();
      return;
    case 11:
    case 16:
      reader.u32();
      return;
    case 12:
    case 13:
    case 14:
    case 15:
    case 17:
      throw new Refused(TABLE_CHANGE);
    default:
      throw new Malformed(`an unknown opcode 0xfc ${sub}`);
  }
}

/// The 0xFD prefix: SIMD.
function prefixedFd(reader: Reader): void {
  const sub = reader.u32();
  if (sub <= 11 || sub === 92 || sub === 93) memarg(reader);
  else if (sub === 12 || sub === 13) reader.skip(16);
  else if (sub >= 21 && sub <= 34) reader.byte();
  else if (sub >= 84 && sub <= 91) {
    memarg(reader);
    reader.byte();
  } else if (sub > 0x113) throw new Malformed(`an unknown opcode 0xfd ${sub}`);
}

/// Skip a constant expression, up to its `end`.
function constExpr(reader: Reader): void {
  for (;;) {
    const op = reader.byte();
    switch (op) {
      case 0x0b:
        return;
      case 0x41:
      case 0x42:
      case 0xd0:
        reader.leb();
        break;
      case 0x43:
        reader.skip(4);
        break;
      case 0x44:
        reader.skip(8);
        break;
      case 0x23:
      case 0xd2:
        reader.u32();
        break;
      case 0xfd:
        reader.u32();
        reader.skip(16);
        break;
      case 0x6a:
      case 0x6b:
      case 0x6c:
      case 0x7c:
      case 0x7d:
      case 0x7e:
        // The extended-constant arithmetic takes no immediates.
        break;
      default:
        // Anything else (the GC proposal's `struct.new`, say) is not read
        // past: misreading its immediates could misread the next global.
        throw new Malformed(`an unknown constant opcode 0x${op.toString(16)}`);
    }
  }
}

/// Read `bytes`' shape. A module that does not parse is not
/// checkpointable.
export function moduleShape(bytes: Uint8Array): ModuleShape {
  try {
    return readShape(bytes);
  } catch (error) {
    if (error instanceof Refused) return { globals: [], reason: error.message };
    return { globals: [], reason: `its code does not parse: ${error instanceof Error ? error.message : String(error)}` };
  }
}

function readShape(bytes: Uint8Array): ModuleShape {
  const reader = new Reader(bytes);
  reader.skip(8);
  // Every global by index: its type, mutability and export names.
  const globals: { type: GlobalType; mutable: boolean; names: string[] }[] = [];
  let importedFuncs = 0;
  let memories = 0;
  let memoryExported = false;
  let start: number | undefined;
  const codes: Code[] = [];
  while (!reader.done()) {
    const id = reader.byte();
    const size = reader.u32();
    const end = reader.at + size;
    switch (id) {
      case 2: {
        // Imports.
        const count = reader.u32();
        for (let i = 0; i < count; i += 1) {
          const module = reader.name();
          const field = reader.name();
          const kind = reader.byte();
          if (kind === 0x00) {
            reader.u32();
            importedFuncs += 1;
          } else if (kind === 0x01) {
            throw new Refused(`it imports a table (${module}.${field}), whose contents are not captured`);
          } else if (kind === 0x02) {
            throw new Refused(`it imports its memory (${module}.${field}) rather than defining one`);
          } else if (kind === 0x03) {
            const type = valueType(reader);
            const mutable = reader.byte() === 1;
            if (mutable) throw new Refused(`it imports the mutable global ${module}.${field}, which is not captured`);
            globals.push({ type, mutable, names: [] });
          } else if (kind === 0x04) {
            reader.byte();
            reader.u32();
          } else throw new Malformed(`an unknown import kind ${kind}`);
        }
        break;
      }
      case 5: {
        const count = reader.u32();
        memories += count;
        for (let i = 0; i < count; i += 1) limits(reader);
        break;
      }
      case 6: {
        const count = reader.u32();
        for (let i = 0; i < count; i += 1) {
          const type = valueType(reader);
          const mutable = reader.byte() === 1;
          constExpr(reader);
          if (mutable && type === "ref") {
            throw new Refused(
              `its mutable global ${globals.length} holds a reference, which a checkpoint cannot capture`,
            );
          }
          globals.push({ type, mutable, names: [] });
        }
        break;
      }
      case 7: {
        const count = reader.u32();
        for (let i = 0; i < count; i += 1) {
          const name = reader.name();
          const kind = reader.byte();
          const index = reader.u32();
          if (kind === 0x02 && name === "memory" && index === 0) memoryExported = true;
          else if (kind === 0x01) throw new Refused(`it exports a table ('${name}'), whose contents are not captured`);
          else if (kind === 0x03) globals[index]?.names.push(name);
        }
        break;
      }
      case 8:
        start = reader.u32();
        break;
      case 10: {
        const count = reader.u32();
        for (let i = 0; i < count; i += 1) {
          const length = reader.u32();
          const body = new Reader(bytes, reader.at, reader.at + length);
          codes.push(walk(body));
          reader.skip(length);
        }
        break;
      }
      default:
        break;
    }
    reader.at = end;
  }
  if (memories !== 1 || !memoryExported) throw new Refused("it does not have exactly one memory, exported as `memory`");
  const hidden = globals.findIndex((global) => global.mutable && global.names.length === 0);
  if (hidden >= 0) {
    throw new Refused(
      `its mutable global ${hidden} is not exported, and a host reads only exported globals ` +
        "(a Rust guest adds -C link-arg=--export=__stack_pointer)",
    );
  }
  if (start !== undefined) {
    // Every function the start function reaches by direct calls; an
    // indirect call could reach any, so it counts as calling an import.
    const seen = new Set([start]);
    const next = [start];
    for (let func = next.shift(); func !== undefined; func = next.shift()) {
      if (func < importedFuncs) throw new Refused("its start function calls an import, which a restore would call again");
      const code = codes[func - importedFuncs];
      if (code === undefined) continue;
      if (code.indirect) {
        throw new Refused(
          "its start function makes an indirect call, which may reach an import a restore would call again",
        );
      }
      for (const callee of code.callees) {
        if (!seen.has(callee)) {
          seen.add(callee);
          next.push(callee);
        }
      }
    }
  }
  const exported: ExportedGlobal[] = [];
  for (const global of globals) {
    if (!global.mutable) continue;
    for (const name of global.names) exported.push({ name, type: global.type });
  }
  return { globals: exported };
}
