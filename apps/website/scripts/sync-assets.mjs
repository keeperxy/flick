// The site deploys without the monorepo. Keep local copies of shared assets.
import { copyFileSync, existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const assets = {
  brand: {
    "flick-horizontal-color.svg": "public/images/flick-logo.svg",
    "flick-horizontal-reversed.svg": "public/images/flick-logo-reversed.svg",
    "flick-app-icon.svg": "public/images/favicon.svg",
    "flick-macos-icon.svg": "public/images/flick-icon.svg",
  },
  player: {
    "flick-player.js": "src/player/flick-player.js",
    "flick-player.css": "src/player/flick-player.css",
    "flick-player.d.ts": "src/player/flick-player.d.ts",
  },
};

const group = process.argv[2];
const site = join(import.meta.dirname, "..");
const check = process.argv.includes("--check");
for (const [file, copy] of Object.entries(assets[group])) {
  const source = `packages/${group}/${file}`;
  const from = join(site, "../..", source);
  const to = join(site, copy);
  if (!check) {
    copyFileSync(from, to);
    console.log(`${source} -> ${copy}`);
  } else if (!existsSync(to) || !readFileSync(from).equals(readFileSync(to))) {
    console.error(`${copy} differs from ${source}. Run npm run sync-${group} and commit the copies.`);
    process.exitCode = 1;
  }
}
