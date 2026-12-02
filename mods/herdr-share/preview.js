import { appHome, checking, exec } from 'herdr';
import * as fs from 'fs/promises';
import { Buffer } from 'buffer';
import { BINARY, DATA_DIR, MOD_NAME } from './runtime.js';

const MAX_BYTES = 6 * 1024 * 1024;
const SAFE_EXT = new Set(['svg', 'png', 'jpg', 'jpeg', 'webp', 'gif']);

const memCache = new Map(); // contentKey -> { relPath, absPath, width, height, isRaster }

function previewDir() {
  const root = appHome();
  if (!root || typeof root !== 'string') throw new Error('App home unavailable');
  return `${root}/data/${MOD_NAME}/preview`;
}

function relDir() {
  return `data/${MOD_NAME}/preview`;
}

function readPngDims(buf) {
  if (!buf || buf.length < 24) return null;
  if (buf[0] !== 0x89 || buf[1] !== 0x50 || buf[2] !== 0x4e || buf[3] !== 0x47) return null;
  const u32 = o => (((buf[o] << 24) | (buf[o + 1] << 16) | (buf[o + 2] << 8) | buf[o + 3]) >>> 0);
  return { width: u32(16), height: u32(20) };
}

async function fileExists(absPath) {
  try {
    return Boolean(await fs.exists(absPath));
  } catch {
    return false;
  }
}

/**
 * Stage an SVG or raster image artifact into `${appHome()}/data/${MOD_NAME}/preview/`
 * using a content-addressed filename so multiple open Herdr tabs share cached PNGs
 * safely without ever clobbering or deleting each other's preview files.
 */
export async function stageArtifactMedia(bundleId, rev, artifact) {
  if (checking()) return null;
  const meta = artifact?.meta;
  if (!meta) return null;
  let ext = meta.kind === 'svg'
    ? 'svg'
    : String(meta.name || '').split('.').pop()?.toLowerCase() || 'png';
  if (ext === 'jpeg') ext = 'jpg';
  if (!SAFE_EXT.has(ext)) return null;

  const sha = String(meta.sha256 || '').replace(/[^a-f0-9]/gi, '').slice(0, 20);
  const key = sha || `${bundleId}-r${rev}-${meta.id}`.replace(/[^A-Za-z0-9._-]/g, '_').slice(0, 64);

  const cached = memCache.get(key);
  if (cached && await fileExists(cached.absPath)) {
    return cached;
  }

  let bytes = null;
  if (artifact.local_path) {
    try { bytes = await fs.readFile(artifact.local_path); } catch { bytes = null; }
  }
  if (!bytes && artifact.content_base64) {
    bytes = Buffer.from(artifact.content_base64, 'base64');
  } else if (!bytes && artifact.text) {
    bytes = Buffer.from(artifact.text, 'utf8');
  }
  if (!bytes || !bytes.length || bytes.length > MAX_BYTES) return null;

  const dir = previewDir();
  await fs.mkdir(dir, { recursive: true });

  let finalAbs = '';
  let finalRel = '';
  let width = 720;
  let height = 320;
  let isRaster = true;

  if (ext === 'svg') {
    const svgName = `s-${key}.svg`;
    const pngName = `s-${key}.png`;
    const svgAbs = `${dir}/${svgName}`;
    const pngAbs = `${dir}/${pngName}`;

    // Reuse already-rasterized PNG on disk if present
    if (await fileExists(pngAbs)) {
      const pngBytes = await fs.readFile(pngAbs);
      const dims = readPngDims(pngBytes);
      if (dims) {
        width = Math.round(dims.width / 2);
        height = Math.round(dims.height / 2);
      }
      finalAbs = pngAbs;
      finalRel = `${relDir()}/${pngName}`;
      isRaster = true;
    } else {
      await fs.writeFile(svgAbs, bytes);
      const args = DATA_DIR ? ['--data-dir', DATA_DIR] : [];
      args.push('rasterize-svg', svgAbs, pngAbs, '--zoom', '2', '--json');
      try {
        const res = await exec(BINARY, args, { timeout: 15000 });
        if (res.code === 0 && await fileExists(pngAbs)) {
          let info = null;
          try { info = JSON.parse(res.stdout || '{}'); } catch { info = null; }
          if (info?.width && info?.height) {
            width = Number(info.width);
            height = Number(info.height);
          } else {
            const pngBytes = await fs.readFile(pngAbs);
            const dims = readPngDims(pngBytes);
            if (dims) {
              width = Math.round(dims.width / 2);
              height = Math.round(dims.height / 2);
            }
          }
          finalAbs = pngAbs;
          finalRel = `${relDir()}/${pngName}`;
          isRaster = true;
        } else {
          finalAbs = svgAbs;
          finalRel = `${relDir()}/${svgName}`;
          isRaster = false;
        }
      } catch {
        finalAbs = svgAbs;
        finalRel = `${relDir()}/${svgName}`;
        isRaster = false;
      }
    }
  } else {
    const fileName = `s-${key}.${ext}`;
    finalAbs = `${dir}/${fileName}`;
    finalRel = `${relDir()}/${fileName}`;
    if (!await fileExists(finalAbs)) {
      await fs.writeFile(finalAbs, bytes);
    }
    const dims = ext === 'png' ? readPngDims(bytes) : null;
    if (dims) {
      width = dims.width;
      height = dims.height;
    }
    isRaster = true;
  }

  const entry = { relPath: finalRel, absPath: finalAbs, width, height, isRaster };
  memCache.set(key, entry);
  return entry;
}

export async function cleanupStalePreviews() {
  // Content-addressed previews are shared across tabs; keep them intact.
}

export async function cleanupAllPreviews() {
  // Content-addressed previews are shared across tabs; keep them intact.
}

async function rasterizeSvgBytes(key, svgBytes) {
  if (checking() || !svgBytes?.length || svgBytes.length > MAX_BYTES) return null;
  const cached = memCache.get(key);
  if (cached && await fileExists(cached.absPath)) return cached;

  const dir = previewDir();
  await fs.mkdir(dir, { recursive: true });
  const svgAbs = `${dir}/${key}.svg`;
  const pngName = `${key}.png`;
  const pngAbs = `${dir}/${pngName}`;

  let width = 720;
  let height = 300;
  let isRaster = false;

  if (await fileExists(pngAbs)) {
    const pngBytes = await fs.readFile(pngAbs);
    const dims = readPngDims(pngBytes);
    if (dims) {
      width = Math.round(dims.width / 2);
      height = Math.round(dims.height / 2);
    }
    isRaster = true;
  } else {
    await fs.writeFile(svgAbs, svgBytes);
    const args = DATA_DIR ? ['--data-dir', DATA_DIR] : [];
    args.push('rasterize-svg', svgAbs, pngAbs, '--zoom', '2', '--json');
    try {
      const res = await exec(BINARY, args, { timeout: 15000 });
      if (res.code === 0 && await fileExists(pngAbs)) {
        let info = null;
        try { info = JSON.parse(res.stdout || '{}'); } catch { info = null; }
        if (info?.width && info?.height) {
          width = Number(info.width);
          height = Number(info.height);
        } else {
          const pngBytes = await fs.readFile(pngAbs);
          const dims = readPngDims(pngBytes);
          if (dims) {
            width = Math.round(dims.width / 2);
            height = Math.round(dims.height / 2);
          }
        }
        isRaster = true;
      }
    } catch { /* fallback */ }
  }

  if (!isRaster) return null;
  const entry = { relPath: `${relDir()}/${pngName}`, absPath: pngAbs, width, height, isRaster: true };
  memCache.set(key, entry);
  return entry;
}

/**
 * Render an inline Markdown ```mermaid``` block to a 2x Retina PNG for native GPUI rendering.
 */
export async function stageInlineMermaid(key, source, title = 'Diagram') {
  if (checking() || !source) return null;
  const cached = memCache.get(key);
  if (cached && await fileExists(cached.absPath)) return cached;

  const dir = previewDir();
  await fs.mkdir(dir, { recursive: true });
  const mmdAbs = `${dir}/${key}.mmd`;
  const pngName = `${key}.png`;
  const pngAbs = `${dir}/${pngName}`;

  let width = 720;
  let height = 300;
  let isRaster = false;

  if (await fileExists(pngAbs)) {
    const pngBytes = await fs.readFile(pngAbs);
    const dims = readPngDims(pngBytes);
    if (dims) {
      width = Math.round(dims.width / 2);
      height = Math.round(dims.height / 2);
    }
    isRaster = true;
  } else {
    await fs.writeFile(mmdAbs, Buffer.from(String(source), 'utf8'));
    const args = DATA_DIR ? ['--data-dir', DATA_DIR] : [];
    args.push('rasterize-mermaid', mmdAbs, pngAbs, '--title', title, '--zoom', '2', '--json');
    try {
      const res = await exec(BINARY, args, { timeout: 20000 });
      if (res.code === 0 && await fileExists(pngAbs)) {
        let info = null;
        try { info = JSON.parse(res.stdout || '{}'); } catch { info = null; }
        if (info?.width && info?.height) {
          width = Number(info.width);
          height = Number(info.height);
        } else {
          const pngBytes = await fs.readFile(pngAbs);
          const dims = readPngDims(pngBytes);
          if (dims) {
            width = Math.round(dims.width / 2);
            height = Math.round(dims.height / 2);
          }
        }
        isRaster = true;
      }
    } catch { /* fallback to native mermaid block */ }
  }

  if (!isRaster) return null;
  const entry = { relPath: `${relDir()}/${pngName}`, absPath: pngAbs, width, height, isRaster: true };
  memCache.set(key, entry);
  return entry;
}

/**
 * Render an inline Markdown ```svg``` block to a 2x Retina PNG for native GPUI rendering.
 */
export async function stageInlineSvg(key, source) {
  if (checking() || !source) return null;
  return rasterizeSvgBytes(key, Buffer.from(String(source), 'utf8'));
}

/**
 * Stage an inline Markdown image source (`data:image/...` or local file path relative to repoRoot).
 */
export async function stageInlineImageSrc(key, src, { repoRoot = null } = {}) {
  if (checking() || !src) return null;
  const cached = memCache.get(key);
  if (cached && await fileExists(cached.absPath)) return cached;

  const raw = String(src).trim();
  let bytes = null;
  let ext = 'png';

  const dataMatch = raw.match(/^data:image\/([a-z0-9.+-]+);base64,(.+)$/i);
  if (dataMatch) {
    const mime = dataMatch[1].toLowerCase();
    ext = mime.includes('svg') ? 'svg' : mime === 'jpeg' ? 'jpg' : mime;
    if (!SAFE_EXT.has(ext)) return null;
    bytes = Buffer.from(dataMatch[2], 'base64');
  } else if (!/^https?:\/\//i.test(raw) && !raw.includes('..')) {
    const absPath = raw.startsWith('/')
      ? raw
      : repoRoot
        ? `${repoRoot.replace(/\/+$/, '')}/${raw.replace(/^\.\//, '')}`
        : null;
    if (!absPath) return null;
    ext = absPath.split('.').pop()?.toLowerCase() || '';
    if (ext === 'jpeg') ext = 'jpg';
    if (!SAFE_EXT.has(ext)) return null;
    if (!await fileExists(absPath)) return null;
    try { bytes = await fs.readFile(absPath); } catch { return null; }
  }

  if (!bytes || !bytes.length || bytes.length > MAX_BYTES) return null;
  if (ext === 'svg') return rasterizeSvgBytes(key, bytes);

  const dir = previewDir();
  await fs.mkdir(dir, { recursive: true });
  const fileName = `${key}.${ext}`;
  const finalAbs = `${dir}/${fileName}`;
  if (!await fileExists(finalAbs)) {
    await fs.writeFile(finalAbs, bytes);
  }
  let width = 720;
  let height = 360;
  const dims = ext === 'png' ? readPngDims(bytes) : null;
  if (dims) {
    width = dims.width;
    height = dims.height;
  }
  const entry = { relPath: `${relDir()}/${fileName}`, absPath: finalAbs, width, height, isRaster: true };
  memCache.set(key, entry);
  return entry;
}
