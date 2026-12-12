import { createFile, MP4BoxBuffer, type Movie, type Sample, type Track } from "mp4box";

export type EmbeddedSubtitle = { id: number; label: string; language: string; vtt: string };

const BLOCK = 256 * 1024;
const MAX_METADATA_BYTES = 64 * 1024 * 1024;
const MAX_SUBTITLE_SAMPLE = 1024 * 1024;
const MAX_SAMPLES = 20000;

function timestamp(seconds: number): string {
  const ms = Math.max(0, Math.round(seconds * 1000));
  return `${String(Math.floor(ms / 3600000)).padStart(2, "0")}:${String(Math.floor(ms / 60000) % 60).padStart(2, "0")}:${String(Math.floor(ms / 1000) % 60).padStart(2, "0")}.${String(ms % 1000).padStart(3, "0")}`;
}

export function subtitleText(codec: string, bytes: Uint8Array): string[] {
  const decoder = new TextDecoder("utf-8");
  if (codec === "tx3g") {
    if (bytes.length < 2) return [];
    const length = (bytes[0] << 8) | bytes[1];
    if (length > bytes.length - 2) throw new Error("Invalid MP4 subtitle sample");
    const text = bytes.subarray(2, 2 + length);
    if (text[0] === 0xfe && text[1] === 0xff) return [new TextDecoder("utf-16be").decode(text.subarray(2))];
    if (text[0] === 0xff && text[1] === 0xfe) return [new TextDecoder("utf-16le").decode(text.subarray(2))];
    return [decoder.decode(text)];
  }
  const text: string[] = [];
  const scan = (start: number, end: number, parent: string) => {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    for (let at = start; at + 8 <= end;) {
      const length = view.getUint32(at);
      if (length < 8 || at + length > end) throw new Error("Invalid WebVTT subtitle sample");
      const kind = decoder.decode(bytes.subarray(at + 4, at + 8));
      if (kind === "vttc") scan(at + 8, at + length, kind);
      else if (kind === "payl" && parent === "vttc") text.push(decoder.decode(bytes.subarray(at + 8, at + length)));
      at += length;
    }
  };
  scan(0, bytes.length, "");
  return text;
}

function cueIntervals(sample: Sample, track: Track): [number, number][] {
  const start = sample.cts / sample.timescale;
  const end = (sample.cts + sample.duration) / sample.timescale;
  if (!track.edits?.length) return [[start, end]];
  let timeline = 0;
  const result: [number, number][] = [];
  for (const edit of track.edits) {
    const duration = edit.segment_duration / track.movie_timescale;
    if (edit.media_time >= 0 && edit.media_rate_integer === 1 && edit.media_rate_fraction === 0) {
      const mediaStart = edit.media_time / track.timescale;
      const from = Math.max(start, mediaStart);
      const to = Math.min(end, mediaStart + duration);
      if (to > from) result.push([timeline + from - mediaStart, timeline + to - mediaStart]);
    }
    timeline += duration;
  }
  return result;
}

/** Read only MP4 metadata and subtitle samples from the authenticated player endpoint. */
export async function extractEmbeddedSubtitles(url: string, size: number, signal: AbortSignal, authorization?: string): Promise<{ tracks: EmbeddedSubtitle[]; unsupported: number }> {
  if (!Number.isSafeInteger(size) || size <= 0) throw new Error("Invalid video size");
  const cache = new Map<number, Uint8Array>();
  const block = async (index: number): Promise<Uint8Array> => {
    const existing = cache.get(index);
    if (existing) { cache.delete(index); cache.set(index, existing); return existing; }
    const start = index * BLOCK;
    const end = Math.min(size - 1, start + BLOCK - 1);
    const headers = new Headers({ Range: `bytes=${start}-${end}` });
    if (authorization) headers.set("Authorization", authorization);
    const response = await fetch(url, { headers, credentials: "same-origin", cache: "no-store", signal });
    if (response.status !== 206 || response.headers.get("Content-Range") !== `bytes ${start}-${end}/${size}`) throw new Error("Video range request failed");
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (bytes.length !== end - start + 1) throw new Error("Incomplete video range");
    cache.set(index, bytes);
    if (cache.size > 8) cache.delete(cache.keys().next().value!);
    return bytes;
  };
  const read = async (start: number, length: number) => {
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(length) || start < 0 || length < 0 || start + length > size) throw new Error("Invalid MP4 sample range");
    const output = new Uint8Array(length);
    for (let position = start; position < start + length;) {
      const chunk = await block(Math.floor(position / BLOCK));
      const offset = position % BLOCK;
      const count = Math.min(chunk.length - offset, start + length - position);
      if (count <= 0) throw new Error("Invalid MP4 block");
      output.set(chunk.subarray(offset, offset + count), position - start);
      position += count;
    }
    return output;
  };
  const file = createFile();
  let info: Movie | undefined;
  let parseError = "";
  file.onReady = (value) => { info = value; };
  file.onError = (_module, message) => { parseError = message; };
  let position = 0, metadataBytes = 0;
  while (!info && position < size && metadataBytes < MAX_METADATA_BYTES) {
    const length = Math.min(BLOCK, size - position);
    const bytes = await read(position, length);
    const next = file.appendBuffer(MP4BoxBuffer.fromArrayBuffer(bytes.buffer, position));
    if (parseError) throw new Error("Could not parse MP4 metadata");
    metadataBytes += length;
    position = Number.isSafeInteger(next) && next > position ? next : position + length;
  }
  if (!info) throw new Error("Could not find supported MP4 metadata");
  const movie = info as Movie;
  const candidates = movie.tracks.filter((track) => track.type === "subtitles" || /^(tx3g|wvtt|stpp)(\.|$)/i.test(track.codec));
  if (movie.isFragmented) return { tracks: [], unsupported: candidates.length };
  const supported = candidates.filter((track) => /^(tx3g|wvtt)(\.|$)/i.test(track.codec));
  const tracks: EmbeddedSubtitle[] = [];
  for (const track of supported) {
    const codec = track.codec.slice(0, 4).toLowerCase();
    const samples = file.getTrackSamplesInfo(track.id) ?? [];
    if (samples.length > MAX_SAMPLES) throw new Error("Embedded subtitle track has too many samples");
    const cues: string[] = [];
    for (const sample of samples) {
      if (!sample.size) continue;
      if (sample.size > MAX_SUBTITLE_SAMPLE) throw new Error("Embedded subtitle sample is too large");
      const content = await read(sample.offset, sample.size);
      const texts = subtitleText(codec, content).filter((value) => value.trim());
      for (const [start, end] of cueIntervals(sample, track)) {
        if (end <= start) continue;
        for (const text of texts) cues.push(`${timestamp(start)} --> ${timestamp(end)}\n${text.replace(/\r\n?/g, "\n").replace(/\n\n+/g, "\n")}\n`);
      }
    }
    if (cues.length) tracks.push({ id: track.id, label: `Embedded ${track.language && track.language !== "und" ? `${track.language} ` : ""}(track ${track.id})`, language: track.language || "und", vtt: `WEBVTT\n\n${cues.join("\n")}` });
  }
  return { tracks, unsupported: candidates.length - supported.length };
}
