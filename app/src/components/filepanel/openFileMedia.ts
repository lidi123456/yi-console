import { AUDIO_EXTS, VIDEO_EXTS } from '../../embedMarkdown';
import type { FsReadResult, OpenCommitFile, OpenDiskFile } from '../../fileTabPredicates';
import { errorToast } from '../../store';
import { rpc } from '../../transport';
import { previewFileUrl, supportsImagePdfStreamPreview } from '../Browser';
import { extOf, IMAGE_MIME, unverbatim } from './utils';

export async function readCommitTabFile(opts: {
  hostId: string;
  cwd: string;
  ct: { hash: string; baseHash?: string; rel: string };
  path: string;
  nextFileRev: () => number;
  quiet: boolean;
}): Promise<OpenCommitFile | null> {
  const { hostId, cwd, ct, path, nextFileRev, quiet } = opts;
  try {
    if (ct.baseHash) {
      const r = await rpc<{ files: { path: string; status: string; diff: string }[] }>(hostId, 'git.reviewScope', {
        cwd,
        mode: 'range',
        range: `${ct.baseHash}..${ct.hash}`,
        diff: true,
        paths: [ct.rel],
      });
      const f = r.files.find((x) => x.path === ct.rel);
      const rangeLabel = `${ct.baseHash.slice(0, 7)}..${ct.hash.slice(0, 7)}`;
      const commit = {
        hash: ct.hash,
        baseHash: ct.baseHash,
        rel: ct.rel,
        subject: rangeLabel,
        message: '',
        author: '',
        time: 0,
        status: f?.status ?? '',
        diff: f?.diff ?? '',
      };
      return { kind: 'commit', path, rev: nextFileRev(), commit };
    }
    const r = await rpc<{
      hash: string;
      author: string;
      time: number;
      message: string;
      files: { path: string; status: string; diff: string }[];
    }>(hostId, 'git.show', {
      cwd,
      hash: ct.hash,
      paths: [ct.rel],
    });
    const f = r.files.find((x) => x.path === ct.rel);
    const commit = {
      hash: r.hash,
      rel: ct.rel,
      subject: r.message.split('\n')[0],
      message: r.message,
      author: r.author,
      time: r.time,
      status: f?.status ?? '',
      diff: f?.diff ?? '',
    };
    return { kind: 'commit', path, rev: nextFileRev(), commit };
  } catch (e) {
    if (!quiet) errorToast(e);
    return null;
  }
}

/** Read image, PDF, video, or audio disk files; returns `null` when `diskPath` is not a handled media format. */
export async function readMediaDiskFile(opts: {
  hostId: string;
  isLocal: boolean;
  diskPath: string;
  nextFileRev: () => number;
}): Promise<OpenDiskFile | null> {
  const { hostId, isLocal, diskPath, nextFileRev } = opts;
  const ext = extOf(diskPath);
  const mime = IMAGE_MIME[ext];
  if (mime) {
    if (isLocal && (await supportsImagePdfStreamPreview())) {
      const r = await previewFileUrl(hostId, diskPath, 'image');
      return {
        kind: 'image',
        path: unverbatim(r.path || diskPath),
        size: r.size ?? 0,
        modified: r.modified ?? 0,
        image: r.url,
        rev: nextFileRev(),
      };
    }
    const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', {
      path: diskPath,
      image: true,
    });
    return {
      kind: 'image',
      path: unverbatim(r.path || diskPath),
      size: r.size,
      modified: r.modified,
      image: `data:${mime};base64,${r.base64}`,
      rev: nextFileRev(),
    };
  }
  if (ext === 'pdf') {
    if (isLocal && (await supportsImagePdfStreamPreview())) {
      const r = await previewFileUrl(hostId, diskPath, 'pdf');
      return {
        kind: 'pdf',
        path: unverbatim(r.path || diskPath),
        size: r.size ?? 0,
        modified: r.modified ?? 0,
        pdfSrc: r.url,
        rev: nextFileRev(),
      };
    }
    const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', {
      path: diskPath,
      raw: true,
    });
    return {
      kind: 'pdf',
      path: unverbatim(r.path || diskPath),
      size: r.size,
      modified: r.modified,
      pdf: r.base64,
      rev: nextFileRev(),
    };
  }
  if (VIDEO_EXTS.has(ext) || AUDIO_EXTS.has(ext)) {
    const mediaKind = VIDEO_EXTS.has(ext) ? 'video' : 'audio';
    try {
      const r = await previewFileUrl(hostId, diskPath, mediaKind);
      return {
        kind: mediaKind,
        path: unverbatim(r.path || diskPath),
        size: r.size ?? 0,
        modified: r.modified ?? 0,
        mediaSrc: r.url,
        rev: nextFileRev(),
      };
    } catch (err) {
      const errKey = (err as { detail?: { key?: string } } | null)?.detail?.key;
      if (
        errKey === 'fs.notVideo' ||
        errKey === 'fs.notAudio' ||
        errKey === 'fs.fileTooLarge' ||
        errKey === 'fs.fileTooLargeWithSize' ||
        errKey === 'fs.tooLarge'
      ) {
        try {
          const r = await rpc<FsReadResult>(hostId, 'fs.read', { path: diskPath });
          return {
            kind: 'binary',
            path: unverbatim(r.path || diskPath),
            size: r.size,
            modified: r.modified,
            rev: nextFileRev(),
          };
        } catch {
          return {
            kind: 'binary',
            path: unverbatim(diskPath),
            size: 0,
            modified: 0,
            rev: nextFileRev(),
          };
        }
      }
      throw err;
    }
  }
  return null;
}
