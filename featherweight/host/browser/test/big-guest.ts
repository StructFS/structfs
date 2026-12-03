// A large synthetic guest for the memory measurements (test/memory.test.ts
// and test/memory-bench.ts), assembled here byte by byte: a turn-driven
// Block with a `dataBytes`-byte data segment, its initial memory just
// holding it, whose first turn grows its memory to `pages` pages (as a
// guest's heap grows) and fills the rest of it (or its first
// `filledPages`) with distinct words (no page filled is zero, no two are
// alike) and returns idle with no wake
// set — so it idles until something holds, steps or stops it.

const utf8 = (text: string): number[] => [...new TextEncoder().encode(text)];

function uleb(n: number): number[] {
  const out: number[] = [];
  do {
    let byte = n & 0x7f;
    n = Math.floor(n / 128);
    if (n !== 0) byte |= 0x80;
    out.push(byte);
  } while (n !== 0);
  return out;
}

function sleb(n: number): number[] {
  const out: number[] = [];
  for (;;) {
    const byte = n & 0x7f;
    n >>= 7;
    const done = (n === 0 && (byte & 0x40) === 0) || (n === -1 && (byte & 0x40) !== 0);
    out.push(done ? byte : byte | 0x80);
    if (done) return out;
  }
}

const name = (text: string): number[] => [...uleb(utf8(text).length), ...utf8(text)];
const section = (id: number, content: number[]): number[] => [id, ...uleb(content.length), ...content];
const body = (locals: number[], code: number[]): number[] => {
  const full = [...locals, ...code, 0x0b];
  return [...uleb(full.length), ...full];
};
const i32 = (n: number): number[] => [0x41, ...sleb(n)];

const PAGE = 65536;
/// Where the data segment starts, and the manifest.
const DATA_AT = PAGE;
const MANIFEST_AT = 1024;

/** The guest's wasm bytes. */
export function bigGuest(pages: number, dataBytes = 0, filledPages = pages): Uint8Array {
  const manifest = utf8('{"serialization":"application/json","turn":{"unit":"ticks"}}');
  const fillFrom = DATA_AT + Math.ceil(dataBytes / PAGE) * PAGE;
  const initial = fillFrom / PAGE;
  // The pages past `filledPages` stay zero.
  const end = Math.max(fillFrom + 4, Math.min(pages, filledPages) * PAGE);
  // The data segment: distinct bytes, so its pages are distinct too.
  const data = new Uint8Array(dataBytes);
  const words = new DataView(data.buffer);
  for (let i = 0; i < dataBytes; i += 4) {
    const h = Math.imul(i + 1, 0x9e3779b1) >>> 0;
    words.setUint32(i, (h ^ (h >>> 15)) >>> 0 || 1, true);
  }
  const head = [
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    // Types: (i32) -> i32; (i64) -> i32.
    ...section(1, [0x02, 0x60, 0x01, 0x7f, 0x01, 0x7f, 0x60, 0x01, 0x7e, 0x01, 0x7f]),
    // Functions 0, 1, 2: block_alloc, manifest, turn.
    ...section(3, [0x03, 0x00, 0x00, 0x01]),
    // Its initial memory holds the data; the first turn grows it.
    ...section(5, [0x01, 0x00, ...uleb(initial)]),
    ...section(7, [
      0x04,
      ...name("memory"), 0x02, 0x00,
      ...name("block_alloc"), 0x00, 0x00,
      ...name("manifest"), 0x00, 0x01,
      ...name("turn"), 0x00, 0x02,
    ]),
    ...section(10, [
      0x03,
      // Every answer lands at 2048 (none is read).
      ...body([0x00], i32(2048)),
      ...body([0x00], [
        0x20, 0x00, ...i32(MANIFEST_AT), 0x36, 0x02, 0x00,
        0x20, 0x00, ...i32(manifest.length), 0x36, 0x02, 0x04,
        ...i32(0),
      ]),
      // turn: filled already (the word at 4096 set) → idle; else fill
      // [fillFrom, end) with a hash of each word's address, set the word,
      // idle.
      ...body([0x01, 0x01, 0x7f], [
        ...i32(4096), 0x28, 0x02, 0x00,
        0x04, 0x40, ...i32(1), 0x0f, 0x0b,
        ...i32(pages - initial), 0x40, 0x00, 0x1a,
        ...i32(fillFrom), 0x21, 0x01,
        0x03, 0x40,
        // [p] = h ^ (h >>> 15), h = p * 0x9e3779b1: incompressible, so
        // an OS that compresses idle memory does not hide it from RSS.
        0x20, 0x01,
        0x20, 0x01, ...i32(0x9e3779b1 | 0), 0x6c,
        0x20, 0x01, ...i32(0x9e3779b1 | 0), 0x6c, ...i32(15), 0x76, 0x73,
        0x36, 0x02, 0x00,
        0x20, 0x01, ...i32(4), 0x6a, 0x22, 0x01,
        ...i32(end), 0x49, 0x0d, 0x00,
        0x0b,
        ...i32(4096), ...i32(1), 0x36, 0x02, 0x00,
        ...i32(1),
      ]),
    ]),
  ];
  const segments: number[] = [0x00, ...i32(MANIFEST_AT), 0x0b, ...uleb(manifest.length), ...manifest];
  const dataHead = dataBytes > 0 ? [0x00, ...i32(DATA_AT), 0x0b, ...uleb(dataBytes)] : [];
  const count = dataBytes > 0 ? 2 : 1;
  const sectionBody = [...uleb(count), ...segments, ...dataHead];
  const sectionLength = sectionBody.length + dataBytes;
  const out = new Uint8Array(head.length + 1 + uleb(sectionLength).length + sectionLength);
  out.set(head, 0);
  let at = head.length;
  out[at++] = 11;
  out.set(uleb(sectionLength), at);
  at += uleb(sectionLength).length;
  out.set(sectionBody, at);
  at += sectionBody.length;
  out.set(data, at);
  return out;
}
