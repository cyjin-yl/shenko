// The three node:zlib calls that gzip, gunzip, zcat, tar and rg use.
import { gunzipSync as gunzip, gzipSync as gzip } from "fflate";

export const constants = { Z_BEST_COMPRESSION: 9, Z_BEST_SPEED: 1, Z_DEFAULT_COMPRESSION: -1 };

export function gzipSync(data, { level = 6 } = {}) {
  return gzip(data, { level: level < 0 ? 6 : level });
}

export function gunzipSync(data, { maxOutputLength = Infinity } = {}) {
  // The gzip trailer holds the plain size.
  const size = new DataView(data.buffer, data.byteOffset + data.byteLength - 4, 4).getUint32(0, true);
  if (size > maxOutputLength) throw new RangeError("Cannot create a larger decompressed output");
  return gunzip(data);
}
