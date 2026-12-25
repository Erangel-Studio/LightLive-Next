// Headless WebCodecs VideoDecoder verification for W0-1 captured H.264 Annex-B keyframe.
// Drives local Google Chrome via DevTools Protocol (zero browser download).
import fs from "node:fs";
import http from "node:http";
import { spawn } from "node:child_process";

const framePath = process.argv[2] || "/tmp/ll_w0_1_h264_keyframe.bin";
const codecPath = process.argv[3] || "/tmp/ll_w0_1_codec.txt";

const frameBytes = fs.readFileSync(framePath);
const codecStr = fs.readFileSync(codecPath, "utf8").trim();
const frameB64 = frameBytes.toString("base64");

let resolveDone;
const donePromise = new Promise((r) => (resolveDone = r));

const html = `<!doctype html><html><body><canvas id="c"></canvas><script>
(async () => {
  try {
    if (typeof VideoDecoder === "undefined") {
      throw new Error("VideoDecoder unavailable");
    }
    const raw = Uint8Array.from(atob("${frameB64}"), c => c.charCodeAt(0));
    const codec = "${codecStr}";
    const support = await VideoDecoder.isConfigSupported({
      codec,
      hardwareAcceleration: "prefer-hardware",
      optimizeForLatency: true,
    });
    if (!support.supported) {
      throw new Error("Config not supported: " + JSON.stringify(support));
    }
    let decoded = null;
    let err = null;
    const decoder = new VideoDecoder({
      output(frame) {
        const canvas = document.getElementById("c");
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
        const ctx = canvas.getContext("2d");
        ctx.drawImage(frame, 0, 0);
        decoded = {
          displayWidth: frame.displayWidth,
          displayHeight: frame.displayHeight,
          codedWidth: frame.codedWidth,
          codedHeight: frame.codedHeight,
          format: frame.format,
        };
        frame.close();
      },
      error(e) { err = String(e); }
    });
    decoder.configure({
      codec,
      hardwareAcceleration: "prefer-hardware",
      optimizeForLatency: true,
    });
    decoder.decode(new EncodedVideoChunk({
      type: "key",
      timestamp: 33333,
      data: raw,
    }));
    await decoder.flush();
    decoder.close();
    if (err) throw new Error("Decode error: " + err);
    if (!decoded) throw new Error("No VideoFrame emitted");
    await fetch("/result", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ ok: true, codec, bytes: raw.length, decoded }),
    });
  } catch (e) {
    await fetch("/result", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ ok: false, error: String(e) }),
    });
  }
})();
</script></body></html>`;

const server = http.createServer((req, res) => {
  if (req.url === "/result" && req.method === "POST") {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      res.writeHead(200);
      res.end("ok");
      resolveDone(JSON.parse(body));
    });
    return;
  }
  res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
  res.end(html);
});

await new Promise((r) => server.listen(0, "127.0.0.1", r));
const { port } = server.address();
const url = `http://127.0.0.1:${port}/`;

const chromeBin =
  process.env.CHROME_BIN ||
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

const child = spawn(
  chromeBin,
  [
    "--headless=new",
    "--no-sandbox",
    "--disable-gpu-sandbox",
    "--autoplay-policy=no-user-gesture-required",
    `--user-data-dir=/tmp/ll-webcodecs-probe-${process.pid}`,
    url,
  ],
  { stdio: "ignore" }
);

const timeout = setTimeout(() => {
  resolveDone({ ok: false, error: "Timed out waiting for Chrome WebCodecs result (15s)" });
}, 15000);

const result = await donePromise;
clearTimeout(timeout);
child.kill("SIGKILL");
server.close();
fs.rmSync(`/tmp/ll-webcodecs-probe-${process.pid}`, { recursive: true, force: true });

console.log("WebCodecs probe result:", JSON.stringify(result));
if (!result.ok) {
  process.exit(1);
}
