// What a checkpoint needs to know of a module's shape
// (isotope/spec/16-turns-and-checkpoints.md, *Checkpointable modules*),
// read from its binary: a browser cannot reflect a global's type or
// mutability, nor see a global the module does not export.
//
// The module structure is read here — imports, memories, globals, tables
// and exports — and judged as the native runtime judges it
// (featherweight-runtime's `core_wasm/checkpointable.rs`), with its
// messages. Two checks the native runtime makes need every instruction
// decoded, and are not made here: an instruction that changes a table,
// `data.drop`, and a start function that calls an import (see README.md,
// *Checkpoints*).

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

class Reader {
  at = 0;
  private readonly bytes: Uint8Array;

  constructor(bytes: Uint8Array) {
    this.bytes = bytes;
  }

  byte(): number {
    const byte = this.bytes[this.at];
    if (byte === undefined) throw new Error("unexpected end of the module");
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
      if (shift > 35) throw new Error("a malformed LEB128");
    }
  }

  /// Skip a signed LEB128 (any width).
  sleb(): void {
    while ((this.byte() & 0x80) !== 0) {
      // continue
    }
  }

  skip(n: number): void {
    this.at += n;
    if (this.at > this.bytes.length) throw new Error("unexpected end of the module");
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
      reader.sleb();
      return "ref";
    default:
      return "ref";
  }
}

/// Skip a table's limits (or a memory's).
function limits(reader: Reader): void {
  const flags = reader.byte();
  reader.u32();
  if ((flags & 0x01) !== 0) reader.u32();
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
        reader.sleb();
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
      case 0xd0:
        reader.sleb();
        break;
      case 0xfd:
        reader.u32();
        reader.skip(16);
        break;
      default:
        // The extended-constant arithmetic takes no immediates.
        break;
    }
  }
}

/// Read `bytes`' shape. A module that does not parse is not
/// checkpointable.
export function moduleShape(bytes: Uint8Array): ModuleShape {
  try {
    return readShape(bytes);
  } catch (error) {
    return { globals: [], reason: `its code does not parse: ${error instanceof Error ? error.message : String(error)}` };
  }
}

function readShape(bytes: Uint8Array): ModuleShape {
  const reader = new Reader(bytes);
  reader.skip(8);
  const refuse = (reason: string): ModuleShape => ({ globals: [], reason });
  // Every global by index: its type, mutability and export names.
  const globals: { type: GlobalType; mutable: boolean; names: string[] }[] = [];
  let memories = 0;
  let memoryExported = false;
  while (reader.at < bytes.length) {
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
          if (kind === 0x00) reader.u32();
          else if (kind === 0x01) {
            return refuse(`it imports a table (${module}.${field}), whose contents are not captured`);
          } else if (kind === 0x02) {
            return refuse(`it imports its memory (${module}.${field}) rather than defining one`);
          } else if (kind === 0x03) {
            const type = valueType(reader);
            const mutable = reader.byte() === 1;
            if (mutable) return refuse(`it imports the mutable global ${module}.${field}, which is not captured`);
            globals.push({ type, mutable, names: [] });
          } else if (kind === 0x04) {
            reader.byte();
            reader.u32();
          } else throw new Error(`an unknown import kind ${kind}`);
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
            return refuse(`its mutable global ${globals.length} holds a reference, which a checkpoint cannot capture`);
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
          else if (kind === 0x01) {
            return refuse(`it exports a table ('${name}'), whose contents are not captured`);
          } else if (kind === 0x03) globals[index]?.names.push(name);
        }
        break;
      }
      default:
        break;
    }
    reader.at = end;
  }
  if (memories !== 1 || !memoryExported) return refuse("it does not have exactly one memory, exported as `memory`");
  const hidden = globals.findIndex((global) => global.mutable && global.names.length === 0);
  if (hidden >= 0) {
    return refuse(
      `its mutable global ${hidden} is not exported, and a host reads only exported globals ` +
        "(a Rust guest adds -C link-arg=--export=__stack_pointer)",
    );
  }
  const exported: ExportedGlobal[] = [];
  for (const global of globals) {
    if (!global.mutable) continue;
    for (const name of global.names) exported.push({ name, type: global.type });
  }
  return { globals: exported };
}
