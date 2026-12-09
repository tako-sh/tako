import { deepEqual } from "node:assert/strict";
import { tako } from "tako.sh";

export default function checkDatabaseBindings(): void {
  deepEqual(Object.keys(tako.db), ["messages"]);
}
