import { defineWorkflow } from "tako.sh";

export default defineWorkflow("ping", {
  handler: async (payload: { value: string }) => ({
    value: payload.value,
    pid: process.pid,
  }),
});
