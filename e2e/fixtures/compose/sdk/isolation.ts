// Run inside each web service. Prove its private Redis is reachable before
// checking the same port at the other deployment's live address.
import { connect } from "node:net";

function reachable(host: string): Promise<boolean> {
  return new Promise((resolve, reject) => {
    const socket = connect(6379, host);
    socket.setTimeout(2000);
    socket.once("connect", () => {
      socket.destroy();
      resolve(true);
    });
    socket.once("timeout", () => {
      socket.destroy();
      resolve(false);
    });
    socket.once("error", (error: NodeJS.ErrnoException) => {
      if (["EHOSTUNREACH", "ENETUNREACH", "ECONNREFUSED", "ETIMEDOUT"].includes(error.code ?? ""))
        resolve(false);
      else reject(error);
    });
  });
}

const [own, ...peers] = process.argv.slice(2);
if (!own || !peers.length) throw new Error("Expected both Redis endpoints");
if (!(await reachable(own))) throw new Error("Own Redis is unreachable");
for (const peer of peers) {
  if (await reachable(peer)) throw new Error("Reached another project's private Redis");
}
