import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import { existsSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { extractEmbeddedSubtitles, subtitleText } from "../src/embedded-subtitles.ts";

const payload = Buffer.from("Hello WebVTT");
const box = (type, content) => { const bytes = Buffer.alloc(content.length + 8); bytes.writeUInt32BE(bytes.length, 0); bytes.write(type, 4, 4, "ascii"); content.copy(bytes, 8); return bytes; };
assert.deepEqual(subtitleText("wvtt", box("vttc", box("payl", payload))), ["Hello WebVTT"]);
const utf8 = Buffer.from("Café ☕", "utf8");
const tx3g = Buffer.alloc(utf8.length + 2); tx3g.writeUInt16BE(utf8.length); utf8.copy(tx3g, 2);
assert.deepEqual(subtitleText("tx3g", tx3g), ["Café ☕"]);
assert.throws(() => subtitleText("tx3g", Uint8Array.from([0, 4, 65])));
globalThis.fetch = async () => new Response(new Uint8Array([0]), { status: 200 });
await assert.rejects(extractEmbeddedSubtitles("/video", 1, new AbortController().signal), /range request failed/);

// Generate only synthetic, disposable fixtures under the ignored target directory.
const fixtureDir = fileURLToPath(new URL("../../target/subtitle-fixtures/", import.meta.url));
const captions = fileURLToPath(new URL("./subtitle-fixture.srt", import.meta.url));
await mkdir(fixtureDir, { recursive: true });
const path = (name) => fileURLToPath(new URL(`../../target/subtitle-fixtures/${name}.mp4`, import.meta.url));
const ffmpeg = (args) => {
  const result = spawnSync("ffmpeg", ["-loglevel", "error", ...args], { encoding: "utf8" });
  if (result.status !== 0) throw new Error(`FFmpeg is required to generate subtitle test fixtures: ${result.stderr || result.error?.message}`);
};
if (!existsSync(path("tail"))) ffmpeg(["-f", "lavfi", "-i", "color=c=black:s=160x90:r=2", "-i", captions, "-t", "4", "-c:v", "mpeg4", "-c:s", "mov_text", "-metadata:s:s:0", "language=eng", path("tail")]);
if (!existsSync(path("fast"))) ffmpeg(["-i", path("tail"), "-map", "0", "-c", "copy", "-movflags", "faststart", path("fast")]);
if (!existsSync(path("none"))) ffmpeg(["-i", path("tail"), "-map", "0:v", "-c", "copy", path("none")]);
if (!existsSync(path("large-tail"))) ffmpeg(["-f", "lavfi", "-i", "testsrc=size=640x360:rate=15", "-i", captions, "-t", "30", "-c:v", "mpeg4", "-q:v", "2", "-c:s", "mov_text", "-metadata:s:s:0", "language=eng", path("large-tail")]);
if (!existsSync(path("multi"))) ffmpeg(["-f", "lavfi", "-i", "color=c=black:s=160x90:r=2", "-i", captions, "-i", captions, "-map", "0:0", "-map", "1:0", "-map", "2:0", "-t", "4", "-c:v", "mpeg4", "-c:s", "mov_text", "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=fra", path("multi")]);

for (const name of ["tail", "fast", "large-tail", "multi", "none"]) {
  const bytes = await readFile(new URL(`../../target/subtitle-fixtures/${name}.mp4`, import.meta.url));
  let requests = 0;
  globalThis.fetch = async (_url, options) => {
    requests++;
    const range = /^bytes=(\d+)-(\d+)$/.exec(options.headers.get("Range"));
    assert.ok(range);
    const start = Number(range[1]);
    const end = Number(range[2]);
    return new Response(bytes.subarray(start, end + 1), { status: 206, headers: { "Content-Range": `bytes ${start}-${end}/${bytes.length}` } });
  };
  const result = await extractEmbeddedSubtitles("/video", bytes.length, new AbortController().signal);
  assert.equal(result.tracks.length, name === "multi" ? 2 : name === "none" ? 0 : 1, `${name}: track count`);
  if (name === "none") { process.stdout.write(`${name}: no embedded subtitles passed\n`); continue; }
  assert.match(result.tracks[0].vtt, /Hello from embedded subtitles!/);
  assert.match(result.tracks[0].vtt, /Second line\./);
  assert.match(result.tracks[0].vtt, /00:00:00\.250 --> 00:00:01\.750/);
  if (name === "multi") assert.deepEqual(result.tracks.map((track) => track.language), ["eng", "fra"]);
  assert.ok(requests > 0);
  process.stdout.write(`${name}: embedded subtitles and timing passed (${requests} range requests)\n`);
}
