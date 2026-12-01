#!/usr/bin/env node
// Builds this Cinny source and installs the output into ../webserver/matrix,
// which is what the site serves at /matrix/. See docs/matrix-client.md.
//
// webserver/matrix mixes build output with files the site owns. This script
// replaces only the build output:
//   assets/                 replaced wholesale (hashed bundles, fonts, wasm…)
//   sw.js, pdf.worker.min.js
//   public/locales/, public/android/
// and rewrites the two bundle references (main JS and CSS) in the site-owned
// index.html. It never touches index.html otherwise, config.json,
// manifest.json, public/element-call/ (the site's own call client) or the
// site scripts (e2ee-backup.js, media-auth.js, cosmetics.js, …).
//
// The server serves a precompressed `<file>.gz` when one exists next to the
// file, so .js/.css/.wasm/.ttf outputs get one.
//
// Usage: npm run build:site            (build, then install)
//        npm run build:site -- --no-build   (install an existing dist/)
import { execSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const dist = path.join(root, 'dist');
const target = path.resolve(root, '..', 'webserver', 'matrix');
const GZIP_EXT = new Set(['.js', '.css', '.wasm', '.ttf']);

if (!process.argv.includes('--no-build')) {
  execSync('npx vite build', { cwd: root, stdio: 'inherit' });
}
if (!fs.existsSync(path.join(dist, 'index.html'))) {
  throw new Error(`No build output in ${dist}`);
}
if (!fs.existsSync(path.join(target, 'index.html'))) {
  throw new Error(`${target} does not look like the site's matrix directory`);
}

// Keeps an existing .gz whose content already matches, so unchanged files
// don't show up as modified in git.
const gzip = (file, previous) => {
  const data = fs.readFileSync(file);
  if (previous && zlib.gunzipSync(previous).equals(data)) {
    fs.writeFileSync(`${file}.gz`, previous);
    return;
  }
  fs.writeFileSync(`${file}.gz`, zlib.gzipSync(data, { level: 9 }));
};
const readIfExists = (file) => (fs.existsSync(file) ? fs.readFileSync(file) : undefined);

const copyTree = (from, to) => {
  fs.rmSync(to, { recursive: true, force: true });
  fs.mkdirSync(to, { recursive: true });
  for (const entry of fs.readdirSync(from, { withFileTypes: true })) {
    const src = path.join(from, entry.name);
    const dst = path.join(to, entry.name);
    if (entry.isDirectory()) copyTree(src, dst);
    else if (!entry.name.endsWith('.map')) fs.copyFileSync(src, dst);
  }
};

// 1. Hashed assets.
const assetsDir = path.join(target, 'assets');
const oldGz = new Map();
if (fs.existsSync(assetsDir)) {
  for (const name of fs.readdirSync(assetsDir)) {
    if (name.endsWith('.gz')) oldGz.set(name, fs.readFileSync(path.join(assetsDir, name)));
  }
}
copyTree(path.join(dist, 'assets'), assetsDir);
for (const name of fs.readdirSync(assetsDir)) {
  if (GZIP_EXT.has(path.extname(name))) gzip(path.join(assetsDir, name), oldGz.get(`${name}.gz`));
}

// 2. Unhashed build files.
const workerGz = readIfExists(path.join(target, 'pdf.worker.min.js.gz'));
for (const name of ['sw.js', 'pdf.worker.min.js']) {
  fs.copyFileSync(path.join(dist, name), path.join(target, name));
}
gzip(path.join(target, 'pdf.worker.min.js'), workerGz);
for (const dir of ['locales', 'android']) {
  copyTree(path.join(dist, 'public', dir), path.join(target, 'public', dir));
}

// 3. Point the site's index.html at the new entry bundle and stylesheet.
const built = fs.readFileSync(path.join(dist, 'index.html'), 'utf8');
const entryJs = built.match(/src="\/matrix\/assets\/(index-[\w-]+\.js)"/)?.[1];
const entryCss = built.match(/href="\/matrix\/assets\/(index-[\w-]+\.css)"/)?.[1];
if (!entryJs || !entryCss) throw new Error('Could not find the entry bundle in dist/index.html');

const indexPath = path.join(target, 'index.html');
const index = fs.readFileSync(indexPath, 'utf8');
const jsRef = /\/matrix\/assets\/index-[\w-]+\.js/g;
const cssRef = /\/matrix\/assets\/index-[\w-]+\.css/g;
if ((index.match(jsRef) ?? []).length !== 1 || (index.match(cssRef) ?? []).length !== 1) {
  throw new Error(
    'Expected exactly one bundle and one stylesheet reference in webserver/matrix/index.html'
  );
}
fs.writeFileSync(
  indexPath,
  index.replace(jsRef, `/matrix/assets/${entryJs}`).replace(cssRef, `/matrix/assets/${entryCss}`)
);

console.log(`Installed into ${path.relative(process.cwd(), target)}: ${entryJs}, ${entryCss}`);
