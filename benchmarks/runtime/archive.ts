/// Deterministic USTAR archives, canonical JSON and digests for benchmark fixtures.
import { createHash } from "node:crypto";

export function sha256Bytes(data: Uint8Array): Buffer {
  return createHash("sha256").update(data).digest();
}

export function sha256Hex(data: Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

export function digest(data: Uint8Array): string {
  return `sha256:${sha256Hex(data)}`;
}

export function canonicalValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonicalValue);
  if (value !== null && typeof value === "object") {
    const result: Record<string, unknown> = {};
    for (const key of Object.keys(value as Record<string, unknown>).sort()) {
      result[key] = canonicalValue((value as Record<string, unknown>)[key]);
    }
    return result;
  }
  return value;
}

export function encoded(value: unknown): Buffer {
  return Buffer.from(JSON.stringify(canonicalValue(value)));
}

export type TarMember = {
  name: string;
  content: Uint8Array;
  mode?: number;
  type?: "file" | "directory";
};

function octal(value: number, width: number): string {
  const text = value.toString(8);
  if (text.length > width - 1) {
    throw new Error(`value ${value} does not fit in ${width} octal bytes`);
  }
  return text.padStart(width - 1, "0") + "\0";
}

function header(member: TarMember): Buffer {
  const nameBytes = Buffer.from(member.name);
  if (nameBytes.length > 100) {
    throw new Error(`tar member name too long: ${member.name}`);
  }
  const content = Buffer.from(member.content);
  const directory = member.type === "directory";
  const mode = member.mode ?? (directory ? 0o755 : 0o644);
  const block = Buffer.alloc(512);
  nameBytes.copy(block, 0);
  block.write(octal(mode, 8), 100, "ascii");
  block.write(octal(0, 8), 108, "ascii");
  block.write(octal(0, 8), 116, "ascii");
  block.write(octal(directory ? 0 : content.length, 12), 124, "ascii");
  block.write(octal(0, 12), 136, "ascii");
  block.write("        ", 148, "ascii");
  block.write(directory ? "5" : "0", 156, "ascii");
  block.write("ustar\u000000", 257, "latin1");
  // devmajor/devminor are empty NUL-filled strings for non-device members.
  let checksum = 0;
  for (const byte of block) checksum += byte;
  block.write(
    checksum.toString(8).padStart(6, "0") + "\0 ",
    148,
    "ascii",
  );
  return block;
}

export function archive(members: TarMember[]): Buffer {
  const chunks: Buffer[] = [];
  for (const member of members) {
    chunks.push(header(member));
    if (member.type !== "directory") {
      const content = Buffer.from(member.content);
      chunks.push(content);
      const padding = (512 - (content.length % 512)) % 512;
      if (padding > 0) chunks.push(Buffer.alloc(padding));
    }
  }
  chunks.push(Buffer.alloc(1024));
  const unpadded = chunks.reduce((sum, chunk) => sum + chunk.length, 0);
  const recordSize = 10 * 1024;
  const padding = (recordSize - (unpadded % recordSize)) % recordSize;
  if (padding > 0) chunks.push(Buffer.alloc(padding));
  return Buffer.concat(chunks);
}

export type ParsedMember = {
  name: string;
  content: Buffer;
  type: string;
  mode: number;
};

export function parseTar(input: Buffer): ParsedMember[] {
  const members: ParsedMember[] = [];
  let offset = 0;
  while (offset + 512 <= input.length) {
    const block = input.subarray(offset, offset + 512);
    if (block.every((byte) => byte === 0)) break;
    const readString = (start: number, length: number): string => {
      const field = block.subarray(start, start + length);
      const end = field.indexOf(0);
      return field
        .subarray(0, end < 0 ? field.length : end)
        .toString("utf8");
    };
    let name = readString(0, 100);
    const prefix = readString(345, 155);
    if (prefix) name = `${prefix}/${name}`;
    const modeText = readString(100, 8).trim();
    const sizeText = readString(124, 12).trim();
    const type = String.fromCharCode(block[156] ?? 0);
    const mode = Number.parseInt(modeText || "0", 8);
    const size = Number.parseInt(sizeText || "0", 8);
    if (!Number.isFinite(mode) || !Number.isFinite(size)) {
      throw new Error("invalid tar header");
    }
    const dataStart = offset + 512;
    const padded = Math.ceil(size / 512) * 512;
    if (dataStart + size > input.length) throw new Error("truncated tar member");
    members.push({
      name,
      content: Buffer.from(input.subarray(dataStart, dataStart + size)),
      type,
      mode,
    });
    offset = dataStart + padded;
  }
  return members;
}
