import { Hono } from "hono";
import { secureHeaders } from "hono/secure-headers";
import { serve } from "./serve";

const app = new Hono();
app.use("*", secureHeaders());
app.get("/", (ctx) => ctx.text("ok"));
app.get("/items/:id", (ctx) => ctx.json({ id: ctx.req.param("id") }));
serve(app.fetch);
