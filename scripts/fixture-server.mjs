// Serves benchmark fixtures over HTTP on 127.0.0.1 (P2-01).
//
//   cargo run --release --features perf-fixtures --example gen_fixtures -- M fixtures
//   node scripts/fixture-server.mjs fixtures 8790
//
// Then add an M3U source with http://127.0.0.1:8790/M.m3u and EPG http://127.0.0.1:8790/M.xml.
//
//   GET /<file>              the file, with Content-Length
//   GET /<file>?chunked=1    Transfer-Encoding: chunked, 64 KiB chunks
//   GET /<file>?gzip=1       gzip-encoded (Content-Encoding: gzip)
//   GET /<file>?reset=N      sends the first N bytes, then resets the connection (a cut-off download)
//   GET /<file>?delay=MS     waits MS milliseconds before answering
//
// Only files directly inside <dir> are served. Listens on 127.0.0.1 only.

import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import zlib from "node:zlib";

const [dirArg = ".", portArg = "8790"] = process.argv.slice(2);
const root = path.resolve(dirArg);
const port = Number(portArg);

const types = { ".m3u": "audio/x-mpegurl", ".m3u8": "application/vnd.apple.mpegurl", ".xml": "application/xml", ".json": "application/json" };

http
  .createServer(async (req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    const name = decodeURIComponent(url.pathname.replace(/^\/+/, ""));
    const file = path.join(root, name);
    if (!name || name.includes("/") || name.includes("\\") || path.dirname(file) !== root || !fs.existsSync(file)) {
      res.writeHead(404).end("not found");
      log(req, 404);
      return;
    }
    const delay = Number(url.searchParams.get("delay") || 0);
    if (delay > 0) await new Promise((r) => setTimeout(r, delay));
    const size = fs.statSync(file).size;
    const type = types[path.extname(file).toLowerCase()] || "application/octet-stream";
    const reset = url.searchParams.has("reset") ? Number(url.searchParams.get("reset")) : null;

    if (reset !== null) {
      res.writeHead(200, { "Content-Type": type, "Content-Length": size });
      const stream = fs.createReadStream(file, { start: 0, end: Math.max(0, Math.min(reset, size) - 1) });
      stream.pipe(res, { end: false });
      stream.on("end", () => setTimeout(() => req.socket.resetAndDestroy ? req.socket.resetAndDestroy() : req.socket.destroy(), 50));
      log(req, `200 reset after ${reset} B`);
      return;
    }
    if (url.searchParams.get("gzip") === "1") {
      res.writeHead(200, { "Content-Type": type, "Content-Encoding": "gzip" });
      fs.createReadStream(file).pipe(zlib.createGzip()).pipe(res);
      log(req, "200 gzip");
      return;
    }
    if (url.searchParams.get("chunked") === "1") {
      res.writeHead(200, { "Content-Type": type, "Transfer-Encoding": "chunked" });
      fs.createReadStream(file, { highWaterMark: 64 * 1024 }).pipe(res);
      log(req, "200 chunked");
      return;
    }
    res.writeHead(200, { "Content-Type": type, "Content-Length": size });
    fs.createReadStream(file).pipe(res);
    log(req, 200);
  })
  .listen(port, "127.0.0.1", () => console.log(`serving ${root} on http://127.0.0.1:${port}/`));

function log(req, status) {
  console.log(`${new Date().toISOString()} ${req.method} ${req.url} ${status}`);
}
