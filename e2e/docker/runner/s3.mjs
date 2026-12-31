// Terminate TLS in front of the same S3 server as tako dev. Preserve Host
// verbatim because both S3 clients and presigned URLs sign it.
import { readFileSync, writeFileSync } from "node:fs";
import { request } from "node:http";
import { createServer } from "node:https";

const { endpoint, access_key_id, secret_access_key } = JSON.parse(process.env.TAKO_BOOTSTRAP_DATA)
  .storages.objects;
const port = Number(process.argv[2]);
createServer({ key: readFileSync("../key.pem"), cert: readFileSync("../cert.pem") }, (req, res) => {
  const upstream = request(
    endpoint + req.url,
    { method: req.method, headers: req.headers },
    (r) => {
      res.writeHead(r.statusCode, r.headers);
      r.pipe(res);
    },
  );
  upstream.on("error", () => res.destroy());
  req.pipe(upstream);
}).listen(port, "0.0.0.0", () => {
  writeFileSync("credentials", [access_key_id, secret_access_key, ""].join("\n"), { mode: 0o600 });
});
