export default async function release(argument: string) {
  const input = await Bun.file("migrations/input.txt").text();
  if (input.trim() === "fail-hook") throw new Error("fixture migration failed");
  if (argument !== "argument with spaces") throw new Error("release arguments were split");
  const data = process.env.TAKO_DATA_DIR;
  if (!data) throw new Error("missing TAKO_DATA_DIR");
  await Bun.write(`${data}/migration.txt`, input);
}
