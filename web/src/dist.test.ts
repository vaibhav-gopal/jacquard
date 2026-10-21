import { expect, test } from "bun:test";

// The controller embeds the checked-in build (the Nix build runs no
// JavaScript tooling), so it must match the sources: `bun run build`.
test("dist/app.js is the current build", async () => {
  const out = await Bun.build({ entrypoints: [`${import.meta.dir}/main.ts`], target: "browser", minify: true });
  expect(out.success).toBe(true);
  const built = await out.outputs[0]!.text();
  const checkedIn = await Bun.file(`${import.meta.dir}/../dist/app.js`).text();
  expect(checkedIn.replaceAll("\r\n", "\n")).toBe(built);
});
