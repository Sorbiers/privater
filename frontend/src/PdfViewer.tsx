import { useEffect, useRef, useState } from "react";
import type { PDFDocumentLoadingTask, PDFDocumentProxy, RenderTask } from "pdfjs-dist";
import "./pdf.css";

type PdfItem = { id: string; filename: string; hasThumbnail: boolean };

async function pdfLibrary() {
  const [pdf, worker] = await Promise.all([
    import("pdfjs-dist"),
    import("pdfjs-dist/build/pdf.worker.min.mjs?url"),
  ]);
  pdf.GlobalWorkerOptions.workerSrc = worker.default;
  return pdf;
}

async function openPdf(bytes: Uint8Array) {
  const pdf = await pdfLibrary();
  return pdf.getDocument({ data: bytes, useSystemFonts: true });
}

export async function pdfThumbnail(bytes: Uint8Array): Promise<Blob> {
  const task = await openPdf(bytes);
  try {
    const document = await task.promise;
    const page = await document.getPage(1);
    const natural = page.getViewport({ scale: 1 });
    const viewport = page.getViewport({ scale: Math.min(1, 400 / natural.width, 400 / natural.height) });
    const canvas = window.document.createElement("canvas");
    canvas.width = Math.max(1, Math.ceil(viewport.width));
    canvas.height = Math.max(1, Math.ceil(viewport.height));
    await page.render({ canvas, viewport, background: "white" }).promise;
    return await new Promise<Blob>((resolve, reject) => canvas.toBlob((blob) => blob ? resolve(blob) : reject(new Error("Could not create PDF thumbnail")), "image/jpeg", 0.8));
  } finally { await task.destroy(); }
}

let thumbnailActive = 0;
const thumbnailQueue: (() => void)[] = [];
async function thumbnailSlot(): Promise<() => void> {
  if (thumbnailActive >= 2) await new Promise<void>((resolve) => thumbnailQueue.push(resolve));
  else thumbnailActive++;
  return () => { const next = thumbnailQueue.shift(); if (next) next(); else thumbnailActive--; };
}

export function PdfThumbnail({ item, token }: { item: PdfItem; token: string }) {
  const ref = useRef<HTMLSpanElement>(null);
  const [url, setUrl] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    let object = "";
    const observer = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      void (async () => {
        const release = await thumbnailSlot();
        try {
          if (controller.signal.aborted) return;
          const response = await fetch(`/api/files/${item.id}/${item.hasThumbnail ? "thumbnail" : "content"}`, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store", signal: controller.signal });
          if (!response.ok) throw new Error("PDF thumbnail unavailable");
          const blob = item.hasThumbnail ? await response.blob() : await pdfThumbnail(new Uint8Array(await response.arrayBuffer()));
          if (!controller.signal.aborted) { object = URL.createObjectURL(blob); setUrl(object); }
        } catch { /* Keep the PDF icon when a thumbnail cannot be rendered. */ }
        finally { release(); }
      })();
    }, { rootMargin: "100px" });
    if (ref.current) observer.observe(ref.current);
    return () => { controller.abort(); observer.disconnect(); if (object) URL.revokeObjectURL(object); };
  }, [item.id, item.hasThumbnail, token]);
  return <span ref={ref} className="pdf-thumbnail">{url ? <img src={url} alt="" /> : <span className="file-icon">PDF</span>}</span>;
}

export function PdfViewer({ item, token, onClose }: { item: PdfItem; token: string; onClose: () => void }) {
  const [document, setDocument] = useState<PDFDocumentProxy | null>(null);
  const [page, setPage] = useState(1);
  const [zoom, setZoom] = useState(1);
  const [error, setError] = useState("");
  const [rendering, setRendering] = useState(false);
  const canvas = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const controller = new AbortController();
    let task: PDFDocumentLoadingTask | null = null;
    void (async () => {
      try {
        const response = await fetch(`/api/files/${item.id}/content`, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store", signal: controller.signal });
        if (!response.ok) throw new Error("Could not load this PDF.");
        task = await openPdf(new Uint8Array(await response.arrayBuffer()));
        if (controller.signal.aborted) { await task.destroy(); return; }
        const loaded = await task.promise;
        if (!controller.signal.aborted) setDocument(loaded);
      } catch (reason) {
        if (!controller.signal.aborted) setError(reason instanceof Error && reason.name === "PasswordException" ? "This PDF is password-protected and cannot be previewed." : "Could not preview this PDF. It may be damaged or password-protected.");
      }
    })();
    return () => { controller.abort(); if (task) void task.destroy(); };
  }, [item.id, token]);
  useEffect(() => {
    if (!document || !canvas.current) return;
    let cancelled = false;
    let task: RenderTask | undefined;
    setRendering(true);
    void (async () => {
      try {
        const pdfPage = await document.getPage(page);
        if (cancelled || !canvas.current) return;
        const viewport = pdfPage.getViewport({ scale: zoom });
        const outputScale = Math.min(window.devicePixelRatio || 1, 2);
        const target = window.document.createElement("canvas");
        target.width = Math.ceil(viewport.width * outputScale);
        target.height = Math.ceil(viewport.height * outputScale);
        target.style.width = `${Math.ceil(viewport.width)}px`;
        target.style.height = `${Math.ceil(viewport.height)}px`;
        task = pdfPage.render({ canvas: target, viewport, transform: outputScale === 1 ? undefined : [outputScale, 0, 0, outputScale, 0, 0], background: "white" });
        await task.promise;
        if (!cancelled && canvas.current) {
          const visible = canvas.current;
          visible.width = target.width; visible.height = target.height;
          visible.style.width = target.style.width; visible.style.height = target.style.height;
          visible.getContext("2d")?.drawImage(target, 0, 0);
        }
      } catch { if (!cancelled) setError("Could not render this PDF page."); }
      finally { if (!cancelled) setRendering(false); }
    })();
    return () => { cancelled = true; task?.cancel(); };
  }, [document, page, zoom]);
  return <div className="modal-backdrop pdf-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}><section className="pdf-dialog" role="dialog" aria-modal="true" aria-labelledby="pdf-title"><div className="pdf-heading"><h2 id="pdf-title">{item.filename}</h2><button aria-label="Close PDF preview" onClick={onClose}>×</button></div><div className="pdf-controls"><button disabled={!document || page <= 1} onClick={() => setPage((value) => value - 1)}>Previous</button><span>Page {page} of {document?.numPages ?? "…"}</span><button disabled={!document || page >= document.numPages} onClick={() => setPage((value) => value + 1)}>Next</button><button aria-label="Zoom out" disabled={zoom <= 0.5} onClick={() => setZoom((value) => Math.max(0.5, value - 0.25))}>−</button><span>{Math.round(zoom * 100)}%</span><button aria-label="Zoom in" disabled={zoom >= 3} onClick={() => setZoom((value) => Math.min(3, value + 0.25))}>+</button></div>{error && <p className="error" role="alert">{error}</p>}{(!document || rendering) && !error && <p role="status">Loading PDF…</p>}<div className="pdf-page"><canvas ref={canvas} aria-label={`Page ${page} of ${item.filename}`} /></div></section></div>;
}
