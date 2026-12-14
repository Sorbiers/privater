import { ChangeEvent, DragEvent, StrictMode, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import "./styles.css";
import "./decrypt-failed.css";
import "./progress.css";
import "./action-menu.css";
import { TextDocument, TextEditor } from "./TextEditor";
import { PdfThumbnail, PdfViewer, pdfThumbnail } from "./PdfViewer";

type Status = { locked: boolean; readOnly: boolean; vaultName: string; folderTitle: string | null; castEnabled: boolean; canUnlock: boolean };
type Item = { id: string; filename: string; storageFilename: string; mime: string; size: number; importedMs: number; hasThumbnail: boolean; hasContactSheet: boolean; decryptionFailed: boolean; encrypted: boolean; video?: { width: number; height: number; duration_seconds: number } | null };
type Page = { items: Item[]; page: number; pageSize: number; total: number };
type ThumbnailSize = "S" | "M" | "L" | "XL" | "XXL";
type PageSizeMode = "auto" | 5 | 10 | 20 | 40 | 50 | 100 | 200;
type FolderPage = { path: string; parent: string | null; title: string | null; folders: { name: string; path: string; title: string | null }[] };
type ConflictPolicy = "rename" | "overwrite" | "skip";
type ConflictDecision = ConflictPolicy | "cancel";
type ConflictPrompt = { names: string[]; resolve: (decision: ConflictDecision) => void };
type UploadCandidate = { file: File; directory: string };
type FilenameDecision = "encrypt" | "visible" | "cancel";
type FilenamePrompt = { resolve: (decision: FilenameDecision) => void };

const launch = new URLSearchParams(location.search);
const incomingToken = launch.get("token");
const isLocalBrowser = ["localhost", "127.0.0.1", "[::1]", "::1"].includes(location.hostname);
const localTokenKey = "privater-local-token";
if (incomingToken) {
  sessionStorage.setItem("privater-token", incomingToken);
  if (isLocalBrowser) localStorage.setItem(localTokenKey, incomingToken);
  history.replaceState(null, "", location.pathname);
}
const token = incomingToken ?? (isLocalBrowser ? localStorage.getItem(localTokenKey) : null) ?? sessionStorage.getItem("privater-token") ?? "";

async function api(path: string, init: RequestInit = {}) {
  const headers = new Headers(init.headers);
  headers.set("Authorization", `Bearer ${token}`);
  const response = await fetch(path, { ...init, headers, cache: "no-store" });
  if (response.status === 401 && path === "/api/status") {
    sessionStorage.removeItem("privater-token");
    if (isLocalBrowser && localStorage.getItem(localTokenKey) === token) localStorage.removeItem(localTokenKey);
    location.reload();
  }
  if (!response.ok) throw new Error((await response.text()) || `Request failed (${response.status})`);
  return response;
}

const formatSize = (n: number) => n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`;
const is3mf = (item: { filename: string }) => /\.3mf$/i.test(item.filename);
const isPdf = (item: { mime: string; filename: string }) => item.mime === "application/pdf" || /\.pdf$/i.test(item.filename);
const isTyping = (target: EventTarget | null) => target instanceof HTMLInputElement || target instanceof HTMLSelectElement || target instanceof HTMLTextAreaElement;

function App() {
  const [status, setStatus] = useState<Status | null>(null);
  const [passphrase, setPassphrase] = useState("");
  const [showPassphrase, setShowPassphrase] = useState(false);
  const [pageData, setPageData] = useState<Page>({ items: [], page: 1, pageSize: 40, total: 0 });
  const [filesLoading, setFilesLoading] = useState(true);
  const [page, setPage] = useState(1);
  const [pageSizeMode, setPageSizeMode] = useState<PageSizeMode>(() => {
    const saved = sessionStorage.getItem("privater-page-size");
    return saved === "auto" || saved === null ? "auto" : Number(saved) as PageSizeMode;
  });
  const [autoPageSize, setAutoPageSize] = useState(20);
  const [thumbnailSize, setThumbnailSize] = useState<ThumbnailSize>(() => (sessionStorage.getItem("privater-thumbnail-size") as ThumbnailSize | null) ?? "L");
  const [sort, setSort] = useState("name");
  const [filterText, setFilterText] = useState("");
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [cursor, setCursor] = useState(0);
  const [lightbox, setLightbox] = useState<number | null>(null);
  const [audioItem, setAudioItem] = useState<Item | null>(null);
  const [videoItem, setVideoItem] = useState<Item | null>(null);
  const [pdfItem, setPdfItem] = useState<Item | null>(null);
  const [castItems, setCastItems] = useState<Item[] | null>(null);
  const [castActive, setCastActive] = useState(false);
  const [busy, setBusy] = useState(false);
  const [uploadProgress, setUploadProgress] = useState<number | null>(null);
  const [uploadStage, setUploadStage] = useState("");
  const [conflictPrompt, setConflictPrompt] = useState<ConflictPrompt | null>(null);
  const [filenamePrompt, setFilenamePrompt] = useState<FilenamePrompt | null>(null);
  const [folderDialog, setFolderDialog] = useState<FolderPage | null>(null);
  const [newFolderName, setNewFolderName] = useState<string | null>(null);
  const [folderTitleDraft, setFolderTitleDraft] = useState<string | null>(null);
  const [moveIds, setMoveIds] = useState<string[] | null>(null);
  const [textEditor, setTextEditor] = useState<{ id: string; document: TextDocument } | null>(null);
  const [error, setError] = useState("");
  const [extractedPrompt, setExtractedPrompt] = useState<{ text: string; settings: [string, string][] } | null>(null);
  const [promptCopied, setPromptCopied] = useState(false);
  const [dragging, setDragging] = useState(false);
  const gridRef = useRef<HTMLElement>(null);
  const loadGeneration = useRef(0);

  const loadStatus = useCallback(async () => setStatus(await (await api("/api/status")).json()), []);
  const loadFiles = useCallback(async () => {
    const generation = ++loadGeneration.current;
    const started = performance.now();
    setFilesLoading(true);
    try {
      const search = new URLSearchParams({ page: String(page), pageSize: String(pageSizeMode === "auto" ? autoPageSize : pageSizeMode), sort, q: query });
      const data = await (await api(`/api/files?${search}`)).json() as Page;
      const remaining = 300 - (performance.now() - started);
      if (remaining > 0) await new Promise((resolve) => setTimeout(resolve, remaining));
      if (generation !== loadGeneration.current) return;
      setPageData(data);
      setSelected(new Set());
      setCursor(0);
    } finally {
      if (generation === loadGeneration.current) setFilesLoading(false);
    }
  }, [page, sort, query, pageSizeMode, autoPageSize]);

  useEffect(() => { if (token) loadStatus().catch((e: Error) => setError(e.message)); }, [loadStatus]);
  useEffect(() => { if (status && !status.locked) loadFiles().catch((e: Error) => setError(e.message)); }, [status, loadFiles]);
  useEffect(() => { if (status) document.title = `${status.vaultName} - Privater`; }, [status]);
  useEffect(() => {
    const calculate = () => {
      if (pageSizeMode !== "auto") return;
      const widths: Record<ThumbnailSize, number> = { S: 140, M: 180, L: 220, XL: 280, XXL: 360 };
      const cardWidth = widths[thumbnailSize];
      const columns = Math.max(1, Math.floor((window.innerWidth - 48 + 16) / (cardWidth + 16)));
      const rows = Math.max(1, Math.ceil((window.innerHeight - 190) / (cardWidth * .78 + 82)));
      setAutoPageSize(Math.min(200, Math.max(5, columns * rows)));
    };
    calculate();
    let timer = 0;
    const resize = () => { clearTimeout(timer); timer = window.setTimeout(calculate, 180); };
    addEventListener("resize", resize);
    return () => { clearTimeout(timer); removeEventListener("resize", resize); };
  }, [pageSizeMode, thumbnailSize]);
  useEffect(() => {
    const timer = setTimeout(() => { setPage(1); setQuery(filterText.trim()); }, 1_000);
    return () => clearTimeout(timer);
  }, [filterText]);

  const visuals = useMemo(() => pageData.items.filter((item) => item.mime.startsWith("image/") || item.hasContactSheet), [pageData.items]);
  const totalPages = Math.max(1, Math.ceil(pageData.total / pageData.pageSize));
  const pageNumbers = useMemo(() => {
    const values = new Set([1, totalPages, page - 2, page - 1, page, page + 1, page + 2]);
    return [...values].filter((value) => value >= 1 && value <= totalPages).sort((a, b) => a - b);
  }, [page, totalPages]);

  const toggle = useCallback((id: string) => setSelected((old) => {
    const next = new Set(old);
    next.has(id) ? next.delete(id) : next.add(id);
    return next;
  }), []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (pdfItem) {
        if (event.key === "Escape") setPdfItem(null);
        return;
      }
      if (videoItem) {
        if (event.key === "Escape") closeVideo();
        return;
      }
      if (extractedPrompt !== null) {
        if (event.key === "Escape") setExtractedPrompt(null);
        return;
      }
      if (audioItem) {
        if (event.key === "Escape") setAudioItem(null);
        return;
      }
      if (lightbox !== null) {
        if (event.key === "Escape") setLightbox(null);
        if (event.key === "ArrowRight" && visuals.length) setLightbox((lightbox + 1) % visuals.length);
        if (event.key === "ArrowLeft" && visuals.length) setLightbox((lightbox - 1 + visuals.length) % visuals.length);
        return;
      }
      if (isTyping(event.target) || !pageData.items.length) return;
      const grid = gridRef.current;
      const first = grid?.querySelector<HTMLElement>("article");
      const columns = grid && first ? Math.max(1, Math.round(grid.clientWidth / first.getBoundingClientRect().width)) : 1;
      let next = cursor;
      if (event.key === "ArrowRight") next++;
      else if (event.key === "ArrowLeft") next--;
      else if (event.key === "ArrowDown") next += columns;
      else if (event.key === "ArrowUp") next -= columns;
      else if (event.code === "Space") { event.preventDefault(); toggle(pageData.items[cursor].id); return; }
      else return;
      event.preventDefault();
      next = Math.max(0, Math.min(pageData.items.length - 1, next));
      setCursor(next);
      grid?.querySelector<HTMLElement>(`article[data-index="${next}"]`)?.scrollIntoView({ block: "nearest", inline: "nearest" });
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [audioItem, videoItem, pdfItem, cursor, visuals.length, lightbox, pageData.items, toggle, extractedPrompt]);

  const unlock = async () => {
    setBusy(true); setError("");
    try {
      await api("/api/unlock", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ passphrase }) });
      setPassphrase(""); await loadStatus();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Unlock failed"); }
    finally { setBusy(false); }
  };
  const upload = async (files: FileList | File[] | UploadCandidate[], droppedDirectories: string[] = [], hideFilenames?: boolean) => {
    if (!files.length && !droppedDirectories.length) return;
    setBusy(true); setError(""); setUploadProgress(0); setUploadStage("Checking filenames...");
    const candidates: UploadCandidate[] = Array.from(files as ArrayLike<File | UploadCandidate>).map((value) => value instanceof File ? { file: value, directory: "" } : value);
    try {
      let activePath = "";
      const directories = new Set([...droppedDirectories, ...candidates.map((candidate) => candidate.directory)].filter(Boolean));
      if (directories.size) {
        const active = await (await api("/api/folders")).json() as FolderPage;
        activePath = active.path;
        const ordered = [...directories].sort((left, right) => left.split("/").length - right.split("/").length || left.localeCompare(right));
        for (const directory of ordered) {
          let parent = activePath;
          for (const name of directory.split("/").filter(Boolean)) {
            await api("/api/folders/create", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ parent, name }) });
            parent = joinVaultPath(parent, name);
          }
        }
      }
      const groups = new Map<string, number[]>();
      candidates.forEach((candidate, index) => {
        const destination = candidate.directory ? joinVaultPath(activePath, candidate.directory) : "";
        groups.set(destination, [...(groups.get(destination) ?? []), index]);
      });
      const conflicts: string[] = [];
      const conflictIndices: number[] = [];
      for (const [destination, indices] of groups) {
        const conflictSearch = new URLSearchParams();
        if (destination) conflictSearch.set("path", destination);
        if (hideFilenames !== undefined) conflictSearch.set("hide_filenames", String(hideFilenames));
        const suffix = conflictSearch.size ? `?${conflictSearch}` : "";
        const check = await api(`/api/files/conflicts${suffix}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ filenames: indices.map((index) => candidates[index].file.name) }) });
        const result = await check.json() as { conflicts: string[]; conflictIndices: number[] };
        conflicts.push(...result.conflicts.map((name) => destination ? `${destination}/${name}` : name));
        conflictIndices.push(...result.conflictIndices.map((index) => indices[index]));
      }
      const decision: ConflictDecision = conflicts.length ? await new Promise((resolve) => setConflictPrompt({ names: conflicts, resolve })) : "rename";
      if (decision === "cancel") return;
      const policy = decision;
      const skipped = new Set(decision === "skip" ? conflictIndices : []);
      const uploadFiles = candidates.filter((_, index) => !skipped.has(index));
      if (!uploadFiles.length) {
        await loadFiles();
        return;
      }
      const totalBytes = uploadFiles.reduce((total, candidate) => total + Math.max(1, candidate.file.size), 0);
      let completedBytes = 0;
      for (const [index, candidate] of uploadFiles.entries()) {
        const file = candidate.file;
        const destination = candidate.directory ? joinVaultPath(activePath, candidate.directory) : "";
        setUploadStage(`Preparing ${index + 1} of ${uploadFiles.length}: ${file.name}`);
        const body = new FormData();
        if (isVideoFile(file)) {
          const info = await readVideoInfo(file).catch(() => null);
          if (info) body.append("video_info", new Blob([JSON.stringify(info)], { type: "application/json" }), file.name);
          const preview = await createVideoPreview(file).catch(() => null);
          if (preview) {
            body.append("video_thumbnail", preview.thumbnail, file.name);
            body.append("video_contact_sheet", preview.contactSheet, file.name);
          }
        }
        if (file.type === "application/pdf" || /\.pdf$/i.test(file.name)) {
          const preview = await pdfThumbnail(new Uint8Array(await file.arrayBuffer())).catch(() => null);
          if (preview) body.append("pdf_thumbnail", preview, file.name);
        }
        body.append("files", file);
        await uploadWithProgress(body, policy, file.name, destination, hideFilenames, (fileProgress) => {
          const progress = Math.min(99, Math.round((completedBytes + Math.max(1, file.size) * fileProgress / 100) / totalBytes * 100));
          setUploadProgress(progress);
          setUploadStage(`Uploading ${index + 1} of ${uploadFiles.length}: ${file.name}`);
        });
        completedBytes += Math.max(1, file.size);
        setUploadProgress(Math.round(completedBytes / totalBytes * 100));
      }
      await loadFiles();
    }
    catch (reason) { setError(reason instanceof Error ? reason.message : "Upload failed"); }
    finally { setBusy(false); setDragging(false); setUploadProgress(null); setUploadStage(""); }
  };
  const openBlob = async (path: string, filename: string) => {
    const blob = await (await api(path)).blob(); const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a"); anchor.href = url; anchor.download = filename; anchor.click();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  };
  const closeVideo = () => {
    if (videoItem) void api(`/api/files/${videoItem.id}/playback`, { method: "DELETE" }).catch(() => {});
    setVideoItem(null);
  };
  const openVideo = async (item: Item) => {
    setError("");
    try {
      await api(`/api/files/${item.id}/playback`, { method: "POST" });
      setVideoItem(item);
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Could not start video playback"); }
  };
  const extractComfy = async (item: Item, key: "workflow" | "prompt") => {
    try {
      const bytes = new Uint8Array(await (await api(`/api/files/${item.id}/content`)).arrayBuffer());
      const value = await comfyMetadata(bytes, key);
      if (!value) throw new Error(`No ComfyUI ${key} metadata found in ${item.filename}.`);
      const parsed = JSON.parse(value);
      if (key === "prompt") {
        const positive = positivePrompt(parsed);
        if (!positive) throw new Error("Could not identify a positive prompt in this ComfyUI graph.");
        setPromptCopied(false); setExtractedPrompt({ text: positive, settings: generationSettings(parsed) }); return;
      }
      const url = URL.createObjectURL(new Blob([JSON.stringify(parsed, null, 2)], { type: "application/json" }));
      const anchor = document.createElement("a"); anchor.href = url; anchor.download = `${item.filename.replace(/\.[^.]+$/, "")}.${key}.json`; anchor.click();
      setTimeout(() => URL.revokeObjectURL(url), 60_000);
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Metadata extraction failed"); }
  };
  const downloadMany = async (all = false) => {
    const response = await api("/api/files/download", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ids: all ? [] : [...selected] }) });
    const url = URL.createObjectURL(await response.blob()); const anchor = document.createElement("a"); anchor.href = url; anchor.download = "privater-export.zip"; anchor.click(); setTimeout(() => URL.revokeObjectURL(url), 60_000);
  };
  const remove = async () => {
    if (!selected.size || !confirm(`Permanently delete ${selected.size} encrypted file(s)?`)) return;
    const requested = selected.size;
    setBusy(true); setError(""); setUploadStage(`Deleting ${requested} encrypted file${requested === 1 ? "" : "s"}...`);
    try {
      const response = await api("/api/files/delete", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ids: [...selected] }) });
      const result = await response.json() as { deleted: number; failed: number; errors: string[] };
      setSelected(new Set());
      await loadFiles();
      if (result.failed) setError(`Deleted ${result.deleted} of ${requested} files. ${result.failed} failed; see the backend console for details.`);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Deletion failed");
    } finally {
      setBusy(false); setUploadStage("");
    }
  };
  const refreshFiles = async () => {
    setFilesLoading(true);
    try { await api("/api/refresh", { method: "POST" }); await loadFiles(); }
    catch (reason) { setError(reason instanceof Error ? reason.message : "Refresh failed"); setFilesLoading(false); }
  };
  const openFolders = async (path?: string) => {
    const suffix = path === undefined ? "" : `?path=${encodeURIComponent(path)}`;
    setFolderDialog(await (await api(`/api/folders${suffix}`)).json() as FolderPage);
  };
  const openWorkingFolders = () => { setMoveIds(null); void openFolders(); };
  const openMoveFolders = (ids: string[]) => { setMoveIds(ids); void openFolders(); };
  const createFolder = async () => {
    if (!folderDialog || newFolderName === null) return;
    setBusy(true); setError("");
    try {
      await api("/api/folders/create", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ parent: folderDialog.path, name: newFolderName }) });
      setNewFolderName(null);
      await openFolders(folderDialog.path);
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Folder creation failed"); }
    finally { setBusy(false); }
  };
  const chooseFolder = async (path: string) => {
    setFilesLoading(true); setFolderDialog(null);
    try {
      await api("/api/folders/change", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ path }) });
      setPage(1); await loadStatus();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Folder change failed"); setFilesLoading(false); }
  };
  const saveFolderTitle = async () => {
    if (folderTitleDraft === null) return;
    setBusy(true); setError("");
    try {
      await api("/api/folders/metadata", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ title: folderTitleDraft }) });
      setFolderTitleDraft(null); await loadStatus();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Folder title save failed"); }
    finally { setBusy(false); }
  };
  const moveFiles = async (destination: string) => {
    if (!moveIds?.length) return;
    const requested = moveIds.length;
    setFolderDialog(null); setBusy(true); setError("");
    setUploadStage(`Moving ${requested} encrypted file${requested === 1 ? "" : "s"}...`);
    try {
      const response = await api("/api/files/move", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ids: moveIds, destination }) });
      const result = await response.json() as { moved: number; failed: number; errors: string[] };
      setMoveIds(null); setSelected(new Set()); await loadFiles();
      if (result.failed) setError(`Moved ${result.moved} of ${requested} files. ${result.failed} failed; see the backend console for details.`);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Move failed");
    } finally {
      setBusy(false); setUploadStage("");
    }
  };
  const openText = async (item: Item) => {
    setBusy(true); setError(""); setUploadStage(`Opening ${item.filename}...`);
    try {
      const document = await (await api(`/api/files/${item.id}/text`)).json() as TextDocument;
      setTextEditor({ id: item.id, document });
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Could not open text file"); }
    finally { setBusy(false); setUploadStage(""); }
  };
  const saveText = async (text: string) => {
    if (!textEditor) return;
    setBusy(true); setError(""); setUploadStage(`Encrypting and saving ${textEditor.document.filename}...`);
    try {
      await api(`/api/files/${textEditor.id}/text`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text }) });
      setTextEditor(null); await loadFiles();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Could not save text file"); }
    finally { setBusy(false); setUploadStage(""); }
  };

  const transformFile = async (item: Item) => {
    setBusy(true); setError(""); setUploadStage(`${item.encrypted ? "Decrypting" : "Encrypting"} ${item.filename}...`);
    try {
      await api(`/api/files/${item.id}/transform`, { method: "POST" });
      setSelected(new Set()); await loadFiles();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "File conversion failed"); }
    finally { setBusy(false); setUploadStage(""); }
  };

  const handleDrop = async (data: DataTransfer) => {
    try {
      const dropped = await readDroppedItems(data);
      setDragging(false);
      const decision = await new Promise<FilenameDecision>((resolve) => setFilenamePrompt({ resolve }));
      if (decision === "cancel") return;
      await upload(dropped.candidates, dropped.directories, decision === "encrypt");
    } catch (reason) {
      setDragging(false);
      setError(reason instanceof Error ? reason.message : "Could not read dropped folder");
    }
  };

  const fileMenu = (item: Item, preview = false) => <details key={item.id} className={`file-menu${preview ? " lightbox-menu" : ""}`} onToggle={(event) => { const menu = event.currentTarget; if (preview || !menu.open) return; const panel = menu.querySelector<HTMLDivElement>(":scope > div"); if (!panel) return; panel.style.maxHeight = ""; menu.classList.remove("open-above"); const rect = menu.getBoundingClientRect(); const below = Math.max(0, window.innerHeight - rect.bottom - 14); const above = Math.max(0, rect.top - 14); const openAbove = panel.scrollHeight > below && above > below; menu.classList.toggle("open-above", openAbove); panel.style.maxHeight = `${openAbove ? above : below}px`; }} onClick={(event) => event.stopPropagation()}><summary title={`Actions for ${item.filename}`} aria-label={`Actions for ${item.filename}`}>⋮</summary><div onClick={(event) => { if ((event.target as HTMLElement).closest("button")) event.currentTarget.parentElement?.removeAttribute("open"); }}>{isPdf(item) && <button disabled={item.decryptionFailed} onClick={() => setPdfItem(item)}>Preview PDF</button>}{item.mime.startsWith("audio/") && <button disabled={item.decryptionFailed} onClick={() => setAudioItem(item)}>Play</button>}{item.mime.startsWith("video/") && <button disabled={item.decryptionFailed} onClick={() => void openVideo(item)}>Play video</button>}{status?.castEnabled && /^(image|video|audio)\//.test(item.mime) && <button disabled={item.decryptionFailed} onClick={() => setCastItems([item])}>Cast...</button>}{isEditableText(item.filename) && <button disabled={item.decryptionFailed} onClick={() => openText(item)}>{status?.readOnly ? "View" : "Edit"}</button>}<button disabled={item.decryptionFailed} onClick={() => openBlob(`/api/files/${item.id}/download`, item.filename)}>Download</button>{/\.(png|mp4)$/i.test(item.filename) && <><button disabled={item.decryptionFailed} onClick={() => extractComfy(item, "workflow")}>Extract workflow</button><button disabled={item.decryptionFailed} onClick={() => extractComfy(item, "prompt")}>Extract prompt</button></>}<button disabled={status?.readOnly || item.decryptionFailed || busy} onClick={() => { if (preview) setLightbox(null); void transformFile(item); }}>{item.encrypted ? "Decrypt" : "Encrypt"}</button><button disabled={status?.readOnly} onClick={() => { if (preview) setLightbox(null); openMoveFolders([item.id]); }}>Move to…</button></div></details>;

  if (!token) return isLocalBrowser ? <LocalSession /> : <PairPhone />;
  if (!status) return <main><section className="unlock-card"><h1>Connecting…</h1>{error && <p className="error" role="alert">{error}</p>}</section></main>;
  if (status?.locked && !status.canUnlock) return <main><section className="unlock-card"><div className="mark">P</div><h1>Vault locked</h1><p>Unlock the vault on your laptop, then refresh this page.</p><button onClick={() => void loadStatus()}>Refresh</button>{error && <p className="error">{error}</p>}</section></main>;
  if (!status || status.locked) return <main><section className="unlock-card" aria-labelledby="title"><div className="mark">P</div><p className="eyebrow">LOCAL ENCRYPTED GALLERY</p><h1 id="title">Unlock {status?.vaultName ?? "your vault"}</h1><p className="description">Your passphrase is never stored and cannot be recovered.</p><form onSubmit={(event) => { event.preventDefault(); unlock(); }}><label htmlFor="passphrase">Passphrase</label><div className="password-field"><input id="passphrase" type={showPassphrase ? "text" : "password"} autoFocus value={passphrase} onChange={(event) => setPassphrase(event.target.value)} /><button type="button" className="eye" title={showPassphrase ? "Hide passphrase" : "Show passphrase"} aria-label={showPassphrase ? "Hide passphrase" : "Show passphrase"} onClick={() => setShowPassphrase(!showPassphrase)}>{showPassphrase ? "◉" : "◎"}</button></div><button disabled={busy || !passphrase}>{busy ? "Unlocking..." : "Unlock vault"}</button></form>{error && <p className="error">{error}</p>}</section></main>;

  return <div className={`app thumbs-${thumbnailSize.toLowerCase()}`} aria-busy={filesLoading} onDragEnter={(event) => { event.preventDefault(); setDragging(true); }}>
    <header><div className="brand"><span className="mini-mark">P</span><div><strong>Privater</strong><small><span>{status.vaultName}</span><span aria-hidden="true"> · </span><button className="folder-title" disabled={status.readOnly} title={status.readOnly ? "Folder title" : "Double-click to edit folder title"} onDoubleClick={() => !status.readOnly && setFolderTitleDraft(status.folderTitle ?? "")}>{status.folderTitle ?? "Add title"}</button><span aria-hidden="true"> · </span><span>{pageData.total} files</span></small></div></div><div className="actions"><label className="button primary">Upload<input hidden multiple type="file" onChange={(event: ChangeEvent<HTMLInputElement>) => event.target.files && upload(event.target.files)} /></label><button onClick={openWorkingFolders}>Folder</button><button disabled={filesLoading} onClick={refreshFiles}>{filesLoading ? <><span className="button-spinner" aria-hidden="true" /> Refreshing...</> : "Refresh"}</button><button disabled={!selected.size} onClick={() => downloadMany(false)}>Download selected</button><button onClick={() => downloadMany(true)}>Download all</button>{status.castEnabled && <><button disabled={!selected.size || pageData.items.some((item) => selected.has(item.id) && (!/^(image|video|audio)\//.test(item.mime) || item.decryptionFailed))} onClick={() => setCastItems(pageData.items.filter((item) => selected.has(item.id)))}>Cast queue</button><button onClick={() => { setCastActive(true); setCastItems([]); }}>Cast controls</button></>}<button disabled={!selected.size || status.readOnly || busy} onClick={() => openMoveFolders([...selected])}>Move selected</button><button className="danger" disabled={!selected.size || status.readOnly || busy} onClick={remove}>{busy && uploadStage.startsWith("Deleting") ? "Deleting..." : "Delete"}</button><button onClick={async () => { await api("/api/lock", { method: "POST" }); await loadStatus(); }}>Lock</button></div></header>
    <section className="toolbar"><label><input type="checkbox" checked={pageData.items.length > 0 && selected.size === pageData.items.length} onChange={(event) => setSelected(event.target.checked ? new Set(pageData.items.map((item) => item.id)) : new Set())} /> Select page</label><span>{selected.size} selected</span><input className="filter" type="search" value={filterText} onChange={(event) => setFilterText(event.target.value)} placeholder="Filter by filename..." aria-label="Filter by filename" /><label className="compact-label">Page size<select value={pageSizeMode} onChange={(event) => { const value = event.target.value === "auto" ? "auto" : Number(event.target.value) as PageSizeMode; sessionStorage.setItem("privater-page-size", String(value)); setPageSizeMode(value); setPage(1); }}><option value="auto">Auto ({autoPageSize})</option>{[5,10,20,40,50,100,200].map((size) => <option key={size} value={size}>{size}</option>)}</select></label><label className="compact-label">Thumbnail<select value={thumbnailSize} onChange={(event) => { const value = event.target.value as ThumbnailSize; sessionStorage.setItem("privater-thumbnail-size", value); setThumbnailSize(value); setPage(1); }}><option>S</option><option>M</option><option>L</option><option>XL</option><option>XXL</option></select></label><select aria-label="Sort files" value={sort} onChange={(event) => { setSort(event.target.value); setPage(1); }}><option value="name">Filename</option><option value="newest">Newest</option><option value="size">Largest</option><option value="type">Type</option></select></section>
    {error && <p className="banner error">{error}</p>}
    {!filesLoading && <section className="grid" ref={gridRef}>{pageData.items.map((item, index) => {
      const visualIndex = visuals.findIndex((visual) => visual.id === item.id);
      return <article key={item.id} data-index={index} className={`${selected.has(item.id) ? "selected" : ""} ${cursor === index ? "cursor" : ""}`} onClick={() => setCursor(index)}>
        {item.encrypted && <span className="encrypted-badge" title="Encrypted file" aria-label="Encrypted file">&#128274;</span>}
        {!item.decryptionFailed && <FileTypeBadge item={item} />}
        {item.decryptionFailed ? <div className="preview non-image decrypt-failed" title="Decryption failed: wrong passphrase or salt, unsupported format, or damaged file"><span className="failed-file-icon" aria-label="Decryption failed">!</span></div> : is3mf(item) ? <div className="preview non-image"><ModelThumbnail item={item} /></div> : isPdf(item) ? <button className="preview non-image" title={`Preview ${item.filename}`} onClick={() => setPdfItem(item)}><PdfThumbnail item={item} token={token} /></button> : item.mime.startsWith("video/") && !item.hasContactSheet ? <button className="preview non-image" onClick={() => void openVideo(item)}><span className="file-icon">PLAY VIDEO</span></button> : item.mime.startsWith("image/") || item.hasContactSheet ? <button className="preview" title={`Open ${item.filename}`} onClick={() => setLightbox(visualIndex)}>{item.hasThumbnail ? <AuthImage src={`/api/files/${item.id}/thumbnail`} alt="" /> : <span className="file-icon">{item.mime.startsWith("video/") ? "VIDEO" : "IMAGE"}</span>}</button> : item.mime.startsWith("audio/") ? <button className="preview non-image audio-preview" title={`Play ${item.filename}`} onClick={() => setAudioItem(item)}><span className="audio-icon" aria-hidden="true">♪</span><span>Play audio</span></button> : isEditableText(item.filename) ? <button className="preview non-image" title={`Open ${item.filename}`} onClick={() => openText(item)}><span className="file-icon">{item.filename.split(".").pop()?.slice(0, 4).toUpperCase()}</span></button> : <div className="preview non-image" aria-label={`${item.filename}, use the download button to download`}><span className="file-icon">{item.filename.split(".").pop()?.slice(0, 4).toUpperCase() || "FILE"}</span></div>}
        <div className="meta"><input aria-label={`Select ${item.filename}`} type="checkbox" checked={selected.has(item.id)} onChange={() => toggle(item.id)} /><div><strong title={item.filename === item.storageFilename ? item.filename : `${item.filename} (${item.storageFilename})`}>{item.filename}</strong><small>{item.decryptionFailed ? "Decryption failed" : <>{formatSize(item.size)}{item.mime.startsWith("video/") && <VideoDuration item={item} />}{item.video && ` · ${item.video.width}×${item.video.height}`}</>}</small></div>{fileMenu(item)}</div>
      </article>;
    })}</section>}
    {filesLoading && <section className="gallery-loading" role="status" aria-live="polite"><span className="gallery-spinner" aria-hidden="true" /><h2>Loading encrypted files...</h2><p>Reading and authenticating vault metadata</p></section>}
    {!filesLoading && !pageData.items.length && <section className="empty"><h2>{query ? "No matching files" : "Your vault is empty"}</h2><p>{query ? "Try a different filename filter." : "Drop files here or use Upload. Only encrypted .enc containers will be saved."}</p></section>}
    {!filesLoading && <footer><button disabled={page <= 1} onClick={() => setPage(page - 1)}>Previous</button><nav className="pages" aria-label="Pages">{pageNumbers.map((number, index) => <span key={number}>{index > 0 && number - pageNumbers[index - 1] > 1 && <i>…</i>}<button className={number === page ? "current" : ""} aria-current={number === page ? "page" : undefined} onClick={() => setPage(number)}>{number}</button></span>)}</nav><button disabled={page >= totalPages} onClick={() => setPage(page + 1)}>Next</button></footer>}
    {dragging && <div className="drop" onDragOver={(event) => event.preventDefault()} onDragLeave={() => setDragging(false)} onDrop={(event: DragEvent) => { event.preventDefault(); void handleDrop(event.dataTransfer); }}><div><strong>Drop files or folders to encrypt</strong><span>Folder structure is preserved · plaintext is never stored in the vault</span></div></div>}
    {lightbox !== null && visuals[lightbox] && <div className="lightbox" role="dialog" aria-modal="true" aria-label={visuals[lightbox].filename}>{fileMenu(visuals[lightbox], true)}{error && <p className="banner error lightbox-error" role="alert">{error}</p>}<button className="close" onClick={() => setLightbox(null)}>×</button><button className="nav prev" onClick={() => setLightbox((lightbox - 1 + visuals.length) % visuals.length)}>‹</button><LightboxImage key={visuals[lightbox].id} item={visuals[lightbox]} /><button className="nav next" onClick={() => setLightbox((lightbox + 1) % visuals.length)}>›</button><p>{visuals[lightbox].filename} ({visuals[lightbox].storageFilename})</p></div>}
    {audioItem && <AudioPlayer key={audioItem.id} item={audioItem} onClose={() => setAudioItem(null)} onCast={status.castEnabled ? () => setCastItems([audioItem]) : undefined} />}
    {pdfItem && <PdfViewer key={pdfItem.id} item={pdfItem} token={token} onClose={() => setPdfItem(null)} />}
    {videoItem && <VideoPlayer key={videoItem.id} item={videoItem} onClose={closeVideo} onCast={status.castEnabled ? () => setCastItems([videoItem]) : undefined} />}
    {castItems !== null && <CastDialog items={castItems} initialActive={castActive} onStarted={() => { document.querySelector<HTMLVideoElement>(".video-player-dialog video")?.pause(); document.querySelector<HTMLAudioElement>(".audio-player-dialog audio")?.pause(); }} onClose={() => { setCastItems(null); setCastActive(false); }} />}
    {extractedPrompt !== null && <div className="modal-backdrop"><section className="folder-title-dialog prompt-dialog" role="dialog" aria-modal="true" aria-labelledby="extracted-prompt-title"><h2 id="extracted-prompt-title">Positive prompt</h2><textarea aria-label="Positive prompt" readOnly value={extractedPrompt.text} rows={8} /><dl className="prompt-settings">{extractedPrompt.settings.map(([label, value]) => <div key={label}><dt>{label}</dt><dd>{value}</dd></div>)}</dl><div className="dialog-actions"><button onClick={() => setExtractedPrompt(null)}>Close</button><button className="primary" onClick={() => { void navigator.clipboard.writeText(extractedPrompt.text).then(() => setPromptCopied(true)).catch(() => setError("Could not copy to the clipboard; select and copy the text manually.")); }}>{promptCopied ? "Copied" : "Copy"}</button></div></section></div>}
    {filenamePrompt && <div className="modal-backdrop"><section className="conflict-dialog filename-dialog" role="dialog" aria-modal="true" aria-labelledby="filename-choice-title"><h2 id="filename-choice-title">Encrypt filenames?</h2><p>Choose how files in this dropped batch are named on disk. Original filenames always remain encrypted inside each container.</p><div><button onClick={() => { filenamePrompt.resolve("cancel"); setFilenamePrompt(null); }}>Cancel</button><button onClick={() => { filenamePrompt.resolve("visible"); setFilenamePrompt(null); }}>Keep filenames visible</button><button className="primary" onClick={() => { filenamePrompt.resolve("encrypt"); setFilenamePrompt(null); }}>Encrypt filenames</button></div></section></div>}
    {conflictPrompt && <div className="modal-backdrop"><section className="conflict-dialog" role="dialog" aria-modal="true" aria-labelledby="conflict-title"><h2 id="conflict-title">Files already exist</h2><p>{conflictPrompt.names.length} uploaded filename{conflictPrompt.names.length === 1 ? "" : "s"} already exist in this vault.</p><ul>{conflictPrompt.names.slice(0, 6).map((name) => <li key={name} title={name}>{name}</li>)}{conflictPrompt.names.length > 6 && <li>and {conflictPrompt.names.length - 6} more...</li>}</ul><div><button onClick={() => { conflictPrompt.resolve("cancel"); setConflictPrompt(null); }}>Cancel</button><button onClick={() => { conflictPrompt.resolve("skip"); setConflictPrompt(null); }}>Skip</button><button onClick={() => { conflictPrompt.resolve("rename"); setConflictPrompt(null); }}>Rename new files</button><button className="danger primary-danger" onClick={() => { conflictPrompt.resolve("overwrite"); setConflictPrompt(null); }}>Rewrite existing files</button></div></section></div>}
    {folderDialog && <div className="modal-backdrop"><section className="folder-dialog" role="dialog" aria-modal="true" aria-labelledby="folder-title"><h2 id="folder-title">{moveIds ? `Move ${moveIds.length} file${moveIds.length === 1 ? "" : "s"} to` : "Choose working folder"}</h2><p className="folder-path">/{folderDialog.path}{folderDialog.title && <strong> · {folderDialog.title}</strong>}</p><div className="folder-list">{folderDialog.parent !== null && <button onClick={() => openFolders(folderDialog.parent ?? "")}>Parent folder</button>}{folderDialog.folders.map((folder) => <button key={folder.path} onClick={() => openFolders(folder.path)}><span>Folder: {folder.name}</span>{folder.title && <strong>{folder.title}</strong>}</button>)}{!folderDialog.folders.length && <p>No subfolders</p>}</div><div className="dialog-actions"><button disabled={status.readOnly || busy} onClick={() => setNewFolderName("")}>New folder</button><span className="dialog-spacer" /><button onClick={() => { setFolderDialog(null); setMoveIds(null); }}>Cancel</button><button className="primary" onClick={() => moveIds ? moveFiles(folderDialog.path) : chooseFolder(folderDialog.path)}>{moveIds ? "Move here" : "Use this folder"}</button></div></section></div>}
    {newFolderName !== null && folderDialog && <div className="modal-backdrop nested-modal"><form className="folder-title-dialog" role="dialog" aria-modal="true" aria-labelledby="new-folder-title" onSubmit={(event) => { event.preventDefault(); void createFolder(); }}><h2 id="new-folder-title">New folder</h2><p>Create inside /{folderDialog.path}</p><label htmlFor="new-folder-input">Folder name</label><input id="new-folder-input" autoFocus maxLength={200} value={newFolderName} onChange={(event) => setNewFolderName(event.target.value)} placeholder="New folder" /><div className="dialog-actions"><button type="button" onClick={() => setNewFolderName(null)}>Cancel</button><button className="primary" disabled={busy || !newFolderName.trim()}>Create</button></div></form></div>}
    {folderTitleDraft !== null && <div className="modal-backdrop"><form className="folder-title-dialog" role="dialog" aria-modal="true" aria-labelledby="folder-title-edit" onSubmit={(event) => { event.preventDefault(); void saveFolderTitle(); }}><h2 id="folder-title-edit">Edit folder title</h2><p>Folder: {status.vaultName}</p><label htmlFor="folder-title-input">Title</label><input id="folder-title-input" autoFocus maxLength={200} value={folderTitleDraft} onChange={(event) => setFolderTitleDraft(event.target.value)} placeholder="Optional folder title" /><div className="dialog-actions"><button type="button" onClick={() => setFolderTitleDraft(null)}>Cancel</button><button className="primary" disabled={busy}>Save</button></div></form></div>}
    {busy && <div className="busy upload-status"><div><strong>{uploadProgress === null ? (uploadStage || "Working securely...") : uploadStage}</strong>{uploadProgress !== null && <span>{uploadProgress}%</span>}</div>{uploadProgress !== null && <progress max="100" value={uploadProgress} />}</div>}
    {textEditor && <TextEditor document={textEditor.document} readOnly={status.readOnly} saving={busy} onClose={() => setTextEditor(null)} onSave={saveText} />}
  </div>;
}

function generationSettings(graph: unknown): [string, string][] {
  const nodes = graph as Record<string, { class_type?: string; inputs?: Record<string, unknown> }>;
  const values = new Map<string, Set<string>>();
  const add = (label: string, value: unknown) => {
    if ((typeof value !== "string" && typeof value !== "number") || value === "") return;
    if (!values.has(label)) values.set(label, new Set());
    values.get(label)!.add(String(value));
  };
  const samplers = Object.values(nodes).filter((node) => node?.inputs && (node.inputs.positive !== undefined || /sampler/i.test(node.class_type ?? "")));
  const visited = new Set<string>();
  const visit = (input: unknown) => {
    if (!Array.isArray(input) || typeof input[0] !== "string" || visited.has(input[0])) return;
    visited.add(input[0]);
    const node = nodes[input[0]];
    if (!node?.inputs) return;
    inspect(node);
    for (const [name, value] of Object.entries(node.inputs)) if (!/negative/i.test(name)) visit(value);
  };
  const inspect = (node: { class_type?: string; inputs?: Record<string, unknown> }) => {
    const inputs = node.inputs ?? {};
    add("Model / checkpoint", inputs.ckpt_name ?? inputs.checkpoint_name);
    if (typeof inputs.lora_name === "string") {
      add("LoRAs", `${inputs.lora_name} (model: ${inputs.strength_model ?? "not specified"}, clip: ${inputs.strength_clip ?? "not specified"})`);
    }
    add("Seed", inputs.seed ?? inputs.noise_seed);
    add("Steps", inputs.steps);
    add("CFG", inputs.cfg);
    add("Sampler", inputs.sampler_name);
    add("Scheduler", inputs.scheduler);
  };
  for (const node of samplers) {
    inspect(node);
    for (const [name, input] of Object.entries(node.inputs ?? {})) if (!/negative/i.test(name)) visit(input);
  }
  return ["Model / checkpoint", "LoRAs", "Seed", "Steps", "CFG", "Sampler", "Scheduler"].map((label) => [label, [...(values.get(label) ?? [])].join("\n") || "Not found"]);
}

function positivePrompt(graph: unknown): string | null {
  if (!graph || typeof graph !== "object" || Array.isArray(graph)) return null;
  const nodes = graph as Record<string, { inputs?: Record<string, unknown> }>;
  const found = new Set<string>();
  const visited = new Set<string>();
  const visit = (value: unknown) => {
    if (!Array.isArray(value) || typeof value[0] !== "string" || visited.has(value[0])) return;
    visited.add(value[0]);
    const inputs = nodes[value[0]]?.inputs;
    if (!inputs) return;
    for (const [name, input] of Object.entries(inputs)) {
      if (/negative/i.test(name)) continue;
      if (/^(text|text_[gl]|prompt|positive|positive_prompt)$/i.test(name) && typeof input === "string" && input.trim()) found.add(input.trim());
      else visit(input);
    }
  };
  for (const node of Object.values(nodes)) {
    if (!node?.inputs) continue;
    for (const [name, input] of Object.entries(node.inputs)) {
      if (/^(positive|positive_prompt)$/i.test(name)) {
        if (typeof input === "string" && input.trim()) found.add(input.trim());
        else visit(input);
      }
    }
  }
  return found.size ? [...found].join("\n\n") : null;
}

async function comfyMetadata(bytes: Uint8Array, key: string): Promise<string | null> {
  const decoder = new TextDecoder();
  if (bytes.length >= 8 && bytes[0] === 137 && decoder.decode(bytes.subarray(1, 4)) === "PNG") {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    for (let offset = 8; offset + 12 <= bytes.length;) {
      const length = view.getUint32(offset);
      if (length > bytes.length - offset - 12) break;
      const type = decoder.decode(bytes.subarray(offset + 4, offset + 8));
      const data = bytes.subarray(offset + 8, offset + 8 + length);
      const zero = data.indexOf(0);
      if (zero >= 0 && decoder.decode(data.subarray(0, zero)) === key) {
        if (type === "tEXt") return decoder.decode(data.subarray(zero + 1));
        if (type === "iTXt" && zero + 3 < data.length) {
          const compressed = data[zero + 1];
          const languageEnd = data.indexOf(0, zero + 3);
          const translatedEnd = languageEnd < 0 ? -1 : data.indexOf(0, languageEnd + 1);
          if (translatedEnd < 0) return null;
          const payload = data.subarray(translatedEnd + 1);
          if (!compressed) return decoder.decode(payload);
          const stream = new Blob([new Uint8Array(payload)]).stream().pipeThrough(new DecompressionStream("deflate"));
          return decoder.decode(await new Response(stream).arrayBuffer());
        }
      }
      offset += length + 12;
    }
    return null;
  }
  // MP4 metadata is stored in atoms; scan their UTF-8 payloads for JSON metadata.
  const text = decoder.decode(bytes);
  for (const match of text.matchAll(/\{(?=[\s\S]{0,4096}?"(?:workflow|prompt)"\s*:)/g)) {
    let depth = 0, quoted = false, escaped = false;
    for (let i = match.index; i < Math.min(text.length, match.index + 10_000_000); i++) {
      const c = text[i];
      if (quoted) { if (escaped) escaped = false; else if (c === "\\") escaped = true; else if (c === '"') quoted = false; }
      else if (c === '"') quoted = true;
      else if (c === "{") depth++;
      else if (c === "}" && --depth === 0) {
        try { const object = JSON.parse(text.slice(match.index, i + 1)); if (object && typeof object === "object" && object[key] != null) return typeof object[key] === "string" ? object[key] : JSON.stringify(object[key]); } catch { /* Not a metadata object. */ }
        break;
      }
    }
  }
  return null;
}

function isEditableText(filename: string) {
  return ["md", "json", "toml", "txt"].includes(filename.split(".").pop()?.toLowerCase() ?? "");
}

function joinVaultPath(...parts: string[]) {
  return parts.flatMap((part) => part.replace(/\\/g, "/").split("/")).filter((part) => part && part !== ".").join("/");
}

type DroppedEntry = {
  name: string;
  isFile: boolean;
  isDirectory: boolean;
  file: (success: (file: File) => void, failure?: (error: DOMException) => void) => void;
  createReader: () => { readEntries: (success: (entries: DroppedEntry[]) => void, failure?: (error: DOMException) => void) => void };
};

async function readDroppedItems(data: DataTransfer) {
  const entries = Array.from(data.items)
    .map((item) => (item as unknown as { webkitGetAsEntry?: () => DroppedEntry | null }).webkitGetAsEntry?.() ?? null)
    .filter((entry): entry is DroppedEntry => entry !== null);
  if (!entries.length) return { candidates: Array.from(data.files).map((file) => ({ file, directory: "" })), directories: [] as string[] };
  const candidates: UploadCandidate[] = [];
  const directories: string[] = [];
  const readDirectory = async (entry: DroppedEntry, path: string): Promise<void> => {
    directories.push(path);
    const reader = entry.createReader();
    const children: DroppedEntry[] = [];
    while (true) {
      const batch = await new Promise<DroppedEntry[]>((resolve, reject) => reader.readEntries(resolve, reject));
      if (!batch.length) break;
      children.push(...batch);
    }
    await Promise.all(children.map((child) => readEntry(child, joinVaultPath(path, child.name))));
  };
  const readEntry = async (entry: DroppedEntry, path: string): Promise<void> => {
    if (entry.isDirectory) return readDirectory(entry, path);
    if (!entry.isFile) return;
    const file = await new Promise<File>((resolve, reject) => entry.file(resolve, reject));
    const separator = path.lastIndexOf("/");
    candidates.push({ file, directory: separator < 0 ? "" : path.slice(0, separator) });
  };
  await Promise.all(entries.map((entry) => readEntry(entry, entry.name)));
  return { candidates, directories };
}

function uploadWithProgress(body: FormData, policy: ConflictPolicy, filename: string, destination: string, hideFilenames: boolean | undefined, onProgress: (progress: number) => void) {
  return new Promise<void>((resolve, reject) => {
    const request = new XMLHttpRequest();
    const search = new URLSearchParams({ conflict: policy });
    if (destination) search.set("destination", destination);
    if (hideFilenames !== undefined) search.set("hide_filenames", String(hideFilenames));
    request.open("POST", `/api/files?${search}`);
    request.setRequestHeader("Authorization", `Bearer ${token}`);
    request.upload.onprogress = (event) => { if (event.lengthComputable) onProgress(Math.round(event.loaded / event.total * 100)); };
    request.onerror = () => reject(new Error(`Upload connection failed while sending ${filename}`));
    request.onabort = () => reject(new Error(`Upload was interrupted while sending ${filename}`));
    request.onload = () => request.status >= 200 && request.status < 300 ? resolve() : reject(new Error(request.responseText || `Upload failed (${request.status})`));
    request.send(body);
  });
}

function FileTypeBadge({ item }: { item: Item }) {
  const extension = item.filename.includes(".") ? item.filename.split(".").pop()!.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 8) : "FILE";
  const isVideo = item.mime.startsWith("video/");
  return <span className="type-badge" title={`File type: ${extension || "FILE"}`} aria-label={`File type: ${extension || "FILE"}`}><svg viewBox="0 0 24 24" aria-hidden="true">{isVideo ? <path d="M4 5h11a2 2 0 0 1 2 2v2l4-2v10l-4-2v2a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2Z" /> : <path d="M6 3h8l5 5v13H6z M14 3v5h5" />}</svg>{extension || "FILE"}</span>;
}

const durationRequests = new Map<string, Promise<number | null>>();
const durationQueue: Array<() => void> = [];
let durationActive = 0;

function readVideoDuration(item: Item): Promise<number | null> {
  const existing = durationRequests.get(item.id);
  if (existing) return existing;
  const request = new Promise<number | null>((resolve) => {
    const run = () => {
      durationActive++;
      void (async () => {
        let started = false;
        const video = document.createElement("video");
        try {
          await api(`/api/files/${item.id}/probe`, { method: "POST" });
          started = true;
          video.preload = "metadata";
          const duration = await new Promise<number | null>((done) => {
            const timeout = window.setTimeout(() => done(null), 15000);
            video.onloadedmetadata = () => { clearTimeout(timeout); done(Number.isFinite(video.duration) && video.duration > 0 ? video.duration : null); };
            video.onerror = () => { clearTimeout(timeout); done(null); };
            video.src = `/api/files/${item.id}/probe`;
          });
          return duration;
        } catch { return null; }
        finally {
          video.removeAttribute("src"); video.load();
          if (started) await api(`/api/files/${item.id}/probe`, { method: "DELETE" }).catch(() => {});
        }
      })().then(resolve).finally(() => { durationActive--; durationQueue.shift()?.(); });
    };
    if (durationActive < 3) run(); else durationQueue.push(run);
  });
  durationRequests.set(item.id, request);
  void request.finally(() => { if (durationRequests.get(item.id) === request) durationRequests.delete(item.id); });
  return request;
}

function VideoDuration({ item }: { item: Item }) {
  const ref = useRef<HTMLSpanElement>(null);
  const [duration, setDuration] = useState<number | null>(item.video?.duration_seconds ?? null);
  useEffect(() => {
    if (item.video?.duration_seconds) { setDuration(item.video.duration_seconds); return; }
    let live = true;
    const observer = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      void readVideoDuration(item).then((value) => { if (live) setDuration(value); });
    }, { rootMargin: "100px" });
    if (ref.current) observer.observe(ref.current);
    return () => { live = false; observer.disconnect(); };
  }, [item.id, item.video?.duration_seconds]);
  const seconds = Math.floor(duration ?? 0);
  const formatted = seconds >= 3600 ? `${Math.floor(seconds / 3600)}:${String(Math.floor(seconds / 60) % 60).padStart(2, "0")}:${String(seconds % 60).padStart(2, "0")}` : `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
  return <span ref={ref} className="video-duration" aria-label={duration === null ? undefined : `Video duration ${formatted}`}>{duration === null ? "\u200b" : ` · ${formatted}`}</span>;
}

const modelThumbnailQueue: Array<() => void> = [];
let modelThumbnailActive = 0;

function ModelThumbnail({ item }: { item: Item }) {
  const ref = useRef<HTMLSpanElement>(null);
  const [url, setUrl] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    let object = "";
    const observer = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      const run = () => {
        modelThumbnailActive++;
        void (async () => {
          try {
            if (controller.signal.aborted) return;
            const response = await api(`/api/files/${item.id}/thumbnail`, { signal: controller.signal });
            const blob = await response.blob();
            if (!controller.signal.aborted) { object = URL.createObjectURL(blob); setUrl(object); }
          } catch { /* Some 3MF files do not contain a thumbnail. */ }
          finally { modelThumbnailActive--; modelThumbnailQueue.shift()?.(); }
        })();
      };
      if (modelThumbnailActive < 2) run(); else modelThumbnailQueue.push(run);
    }, { rootMargin: "100px" });
    if (ref.current) observer.observe(ref.current);
    return () => { controller.abort(); observer.disconnect(); if (object) URL.revokeObjectURL(object); };
  }, [item.id]);
  return <span className="model-thumbnail" ref={ref}>{url ? <img src={url} alt="" /> : <span className="file-icon">3MF</span>}</span>;
}

function AuthImage({ src, alt }: { src: string; alt: string }) {
  const [url, setUrl] = useState("");
  useEffect(() => {
    let live = true; let object = ""; setUrl("");
    api(src).then((response) => response.blob()).then((blob) => { object = URL.createObjectURL(blob); if (live) setUrl(object); }).catch(() => {});
    return () => { live = false; if (object) URL.revokeObjectURL(object); };
  }, [src]);
  return url ? <img src={url} alt={alt} /> : <span className="skeleton" />;
}

function LocalSession() {
  return <main><section className="unlock-card"><div className="mark">P</div><h1>Open Privater</h1><p>This browser tab does not have a local session. Open the full Privater address printed in the terminal, or restart Privater to open a new local session.</p></section></main>;
}

function PairPhone() {
  const [code, setCode] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const pair = async () => {
    setBusy(true); setError("");
    try {
      const response = await fetch("/api/pair", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ code }), cache: "no-store" });
      if (!response.ok) throw new Error((await response.text()) || "Pairing failed");
      const result = await response.json() as { token: string };
      sessionStorage.setItem("privater-token", result.token); location.reload();
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Pairing failed"); }
    finally { setBusy(false); }
  };
  return <main><section className="unlock-card"><div className="mark">P</div><h1>Pair phone</h1><p>Unlock the vault on your laptop, then enter its four-digit pairing code.</p><form onSubmit={(event) => { event.preventDefault(); void pair(); }}><label htmlFor="pair-code">Pairing code</label><input id="pair-code" inputMode="numeric" autoComplete="one-time-code" pattern="[0-9]{4}" maxLength={4} required value={code} onChange={(event) => setCode(event.target.value.replace(/\D/g, ""))} /><button disabled={busy || code.length !== 4}>{busy ? "Pairing…" : "Pair"}</button></form>{error && <p className="error" role="alert">{error}</p>}<p>Use only on your trusted Wi‑Fi network.</p></section></main>;
}

type CastDevice = { id: string; name: string; model: string | null };
type CastStatus = { active: boolean; index: number; count: number; filename: string; mime: string; paused: boolean; rate: number; imageCount: number; imageNumber: number; currentTime: number | null; duration: number | null };
type CastSubtitle = { id: number; label: string; language: string; vtt: string };

function CastDialog({ items, initialActive, onStarted, onClose }: { items: Item[]; initialActive: boolean; onStarted: () => void; onClose: () => void }) {
  const [devices, setDevices] = useState<CastDevice[]>([]);
  const [device, setDevice] = useState("");
  const [manualIp, setManualIp] = useState("");
  const [searching, setSearching] = useState(false);
  const [busy, setBusy] = useState(false);
  const [active, setActive] = useState(initialActive);
  const [error, setError] = useState("");
  const [interval, setIntervalSeconds] = useState(8);
  const [sidecar, setSidecar] = useState(false);
  const [subtitleTracks, setSubtitleTracks] = useState<CastSubtitle[]>([]);
  const [subtitleNotice, setSubtitleNotice] = useState("");
  const [subtitleChoice, setSubtitleChoice] = useState("auto");
  const [loadingSubtitles, setLoadingSubtitles] = useState(false);
  const [queueSubtitles, setQueueSubtitles] = useState<Record<string, { text: string; language: string }>>({});
  const [castStatus, setCastStatus] = useState<CastStatus | null>(null);
  const [seekValue, setSeekValue] = useState<number | null>(null);
  const first = items[0];
  const discover = async () => {
    setSearching(true); setError("");
    try { const found = await (await api("/api/cast/devices")).json() as CastDevice[]; setDevices(found); setDevice(found[0]?.id ?? ""); }
    catch (reason) { setError(reason instanceof Error ? reason.message : "Device discovery failed"); }
    finally { setSearching(false); }
  };
  useEffect(() => { if (items.length) void discover(); else void api("/api/cast/status").then((response) => response.json()).then((value: { active: boolean }) => setActive(value.active)).catch(() => {}); }, []);
  useEffect(() => {
    if (!first?.mime.startsWith("video/") || items.length !== 1) return;
    const controller = new AbortController();
    setLoadingSubtitles(true);
    void (async () => {
      try {
        const response = await fetch(`/api/files/${first.id}/subtitles`, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store", signal: controller.signal });
        if (response.ok) setSidecar(true);
        else if (response.status !== 404) setSubtitleNotice("The matching subtitle file could not be read.");
        if (/\.(mp4|m4v|mov)$/i.test(first.filename) || ["video/mp4", "video/quicktime"].includes(first.mime)) {
          const { extractEmbeddedSubtitles } = await import("./embedded-subtitles");
          const result = await extractEmbeddedSubtitles(`/api/files/${first.id}/cast-probe`, first.size, controller.signal, `Bearer ${token}`);
          if (!controller.signal.aborted) setSubtitleTracks(result.tracks);
          if (!controller.signal.aborted && result.unsupported) setSubtitleNotice("Some embedded subtitle tracks use unsupported formats.");
        }
      } catch { if (!controller.signal.aborted) setSubtitleNotice("Could not inspect embedded subtitles; a matching .vtt may still work."); }
      finally { if (!controller.signal.aborted) setLoadingSubtitles(false); }
    })();
    return () => controller.abort();
  }, [first?.id]);
  useEffect(() => {
    if (items.length < 2) return;
    const controller = new AbortController();
    setLoadingSubtitles(true);
    void (async () => {
      const subtitles: Record<string, { text: string; language: string }> = {};
      let total = 0;
      for (const item of items.filter((value) => value.mime.startsWith("video/"))) {
        try {
          const side = await fetch(`/api/files/${item.id}/subtitles`, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store", signal: controller.signal });
          if (side.ok || !/\.(mp4|m4v|mov)$/i.test(item.filename) && !["video/mp4", "video/quicktime"].includes(item.mime)) continue;
          const { extractEmbeddedSubtitles } = await import("./embedded-subtitles");
          const result = await extractEmbeddedSubtitles(`/api/files/${item.id}/cast-probe`, item.size, controller.signal, `Bearer ${token}`);
          const track = result.tracks[0];
          if (track) { total += new TextEncoder().encode(track.vtt).length; if (total <= 4 * 1024 * 1024) subtitles[item.id] = { text: track.vtt, language: track.language }; else setSubtitleNotice("Some embedded subtitles exceed the queue size limit."); }
        } catch { if (!controller.signal.aborted) setSubtitleNotice("Could not inspect subtitles for some queued videos."); }
      }
      if (!controller.signal.aborted) { setQueueSubtitles(subtitles); setLoadingSubtitles(false); }
    })();
    return () => controller.abort();
  }, []);
  const refreshCast = async () => {
    try { const value = await (await api("/api/cast/status")).json() as CastStatus; setCastStatus(value); setActive(value.active); } catch { /* Keep controls available during temporary network errors. */ }
  };
  useEffect(() => {
    if (!active) return;
    void refreshCast();
    const timer = window.setInterval(() => void refreshCast(), 2000);
    return () => window.clearInterval(timer);
  }, [active]);
  const start = async () => {
    setBusy(true); setError("");
    try {
      const selected = subtitleChoice.startsWith("embedded:") ? subtitleTracks.find((track) => String(track.id) === subtitleChoice.slice(9)) : subtitleChoice === "auto" && !sidecar ? subtitleTracks[0] : undefined;
      await api("/api/cast/start", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ device: manualIp.trim() ? `manual:${manualIp.trim()}` : device, ids: items.map((item) => item.id), interval_seconds: interval, subtitle: selected?.vtt, subtitle_language: selected?.language, subtitles: queueSubtitles, disable_subtitles: subtitleChoice === "off" }) });
      onStarted();
      setActive(true);
    } catch (reason) { setError(reason instanceof Error ? reason.message : "Casting failed"); }
    finally { setBusy(false); }
  };
  const control = async (action: string, value?: number) => {
    setBusy(true); setError("");
    try { await api("/api/cast/control", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ action, position: action === "seek" ? value : undefined, rate: action === "speed" ? value : undefined }) }); if (action === "stop") setActive(false); else await refreshCast(); }
    catch (reason) { setError(reason instanceof Error ? reason.message : "Cast command failed"); }
    finally { setBusy(false); }
  };
  return <div className="modal-backdrop cast-backdrop"><section className="folder-title-dialog cast-dialog" role="dialog" aria-modal="true" aria-labelledby="cast-title"><h2 id="cast-title">Cast to TV</h2>{!active && items.length > 0 && <><p>{items.length === 1 ? items[0].filename : `${items.length} files`}</p><label>Chromecast <select value={device} onChange={(event) => setDevice(event.target.value)}><option value="">{searching ? "Searching…" : "Select a device"}</option>{devices.map((value) => <option key={value.id} value={value.id}>{value.name}{value.model ? ` (${value.model})` : ""}</option>)}</select></label><button disabled={searching} onClick={() => void discover()}>Search again</button><label>Or enter Chromecast IP <input inputMode="decimal" placeholder="192.168.1.20" value={manualIp} onChange={(event) => setManualIp(event.target.value)} /></label>{items.length > 1 && items.some((item) => item.mime.startsWith("image/")) && <label>Slide duration <select value={interval} onChange={(event) => setIntervalSeconds(Number(event.target.value))}><option value={0}>Manual</option>{[5,8,10,15,30,60].map((value) => <option key={value} value={value}>{value} seconds</option>)}</select></label>}{items.some((item) => item.mime.startsWith("video/")) && <label>Subtitles <select value={subtitleChoice} onChange={(event) => setSubtitleChoice(event.target.value)} disabled={loadingSubtitles}><option value="auto">{loadingSubtitles ? "Checking subtitles…" : "Automatic"}</option><option value="off">Off</option>{sidecar && <option value="sidecar">Matching .vtt</option>}{subtitleTracks.map((track) => <option key={track.id} value={`embedded:${track.id}`}>{track.label}</option>)}</select></label>}{subtitleNotice && <p role="status">{subtitleNotice}</p>}<p>Media is sent over your trusted local network using HTTP.</p></>}{active && <><p>{castStatus?.filename ?? "Casting is active."}{castStatus && castStatus.count > 1 ? ` (Item ${castStatus.index + 1} of ${castStatus.count})` : ""}</p>{castStatus?.mime.startsWith("image/") && <p>Image {castStatus.imageNumber} of {castStatus.imageCount}</p>}<div className="dialog-actions"><button disabled={busy || !castStatus || castStatus.index === 0} onClick={() => void control("page_up")}>PgUp</button><button disabled={busy || !castStatus || castStatus.index === 0} onClick={() => void control("prev")}>Previous</button><button disabled={busy} onClick={() => void control("pause")}>Pause</button><button disabled={busy} onClick={() => void control("play")}>Play</button><button disabled={busy || !castStatus || castStatus.index + 1 >= castStatus.count} onClick={() => void control("next")}>Next</button><button disabled={busy || !castStatus || castStatus.index + 1 >= castStatus.count} onClick={() => void control("page_down")}>PgDown</button><button disabled={busy} onClick={() => void control("stop")}>Stop casting</button></div>{castStatus && /^(video|audio)\//.test(castStatus.mime) && <><div className="dialog-actions"><button disabled={busy || castStatus.currentTime === null} onClick={() => void control("seek", Math.max(0, (castStatus.currentTime ?? 0) - 10))}>−10 s</button><button disabled={busy || castStatus.currentTime === null} onClick={() => void control("seek", Math.min(castStatus.duration ?? Infinity, (castStatus.currentTime ?? 0) + 10))}>+10 s</button><label>Speed <select disabled={busy} value={castStatus.rate} onChange={(event) => void control("speed", Number(event.target.value))}>{[0.5, 0.75, 1, 1.25, 1.5, 2].map((rate) => <option key={rate} value={rate}>{rate}×</option>)}</select></label></div>{castStatus.duration !== null && castStatus.duration > 0 && <label>Position {Math.floor(seekValue ?? castStatus.currentTime ?? 0)} / {Math.floor(castStatus.duration)} s <input aria-label="Cast playback position" type="range" min="0" max={castStatus.duration} step="1" value={seekValue ?? castStatus.currentTime ?? 0} onChange={(event) => setSeekValue(Number(event.target.value))} onPointerUp={(event) => { const position = Number(event.currentTarget.value); setSeekValue(null); void control("seek", position); }} onKeyUp={(event) => { const position = Number(event.currentTarget.value); setSeekValue(null); void control("seek", position); }} /></label>}</>}</>}{!active && !items.length && <p>Nothing is currently casting. Choose a file or select files for a queue.</p>}{error && <p className="error" role="alert">{error}</p>}<div className="dialog-actions"><button onClick={onClose}>Close</button>{!active && items.length > 0 && <button className="primary" disabled={busy || searching || loadingSubtitles || (!device && !manualIp.trim())} onClick={() => void start()}>{busy ? "Connecting…" : "Start casting"}</button>}</div></section></div>;
}

function VideoPlayer({ item, onClose, onCast }: { item: Item; onClose: () => void; onCast?: () => void }) {
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const ref = useRef<HTMLVideoElement>(null);
  const [tracks, setTracks] = useState<{ index: number; label: string }[]>([]);
  const [selectedTrack, setSelectedTrack] = useState("off");
  const [subtitleUrl, setSubtitleUrl] = useState("");
  const [sidecarChecked, setSidecarChecked] = useState(false);
  const subtitleChoiceMade = useRef(false);
  const [subtitleError, setSubtitleError] = useState("");
  const [embeddedTracks, setEmbeddedTracks] = useState<{ id: number; label: string; language: string; url: string }[]>([]);
  const [embeddedNotice, setEmbeddedNotice] = useState("");
  useEffect(() => {
    if (!/\.(mp4|m4v|mov)$/i.test(item.filename) && !["video/mp4", "video/quicktime"].includes(item.mime)) return;
    const controller = new AbortController();
    const urls: string[] = [];
    setEmbeddedTracks([]); setEmbeddedNotice("");
    void import("./embedded-subtitles").then(({ extractEmbeddedSubtitles }) => extractEmbeddedSubtitles(`/api/files/${item.id}/playback`, item.size, controller.signal)).then(({ tracks: extracted, unsupported }) => {
      if (controller.signal.aborted) return;
      const results = extracted.map(({ id, label, language, vtt }) => {
        const url = URL.createObjectURL(new Blob([vtt], { type: "text/vtt;charset=utf-8" })); urls.push(url);
        return { id, label, language, url };
      });
      setEmbeddedTracks(results);
      if (unsupported) setEmbeddedNotice(`${unsupported} embedded subtitle track${unsupported === 1 ? " is" : "s are"} in an unsupported format.`);
    }).catch(() => { if (!controller.signal.aborted) setEmbeddedNotice("Could not inspect embedded subtitles for this video."); });
    return () => { controller.abort(); urls.forEach((url) => URL.revokeObjectURL(url)); };
  }, [item.id, item.filename, item.mime, item.size]);
  useEffect(() => {
    const controller = new AbortController();
    let object = "";
    setSubtitleUrl(""); setSubtitleError(""); setSidecarChecked(false); subtitleChoiceMade.current = false;
    void (async () => {
      try {
        const response = await fetch(`/api/files/${item.id}/subtitles`, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store", signal: controller.signal });
        if (response.status === 404) return;
        if (!response.ok) throw new Error((await response.text()) || "Subtitle loading failed");
        const text = await response.text();
        if (controller.signal.aborted) return;
        object = URL.createObjectURL(new Blob([text], { type: "text/vtt;charset=utf-8" }));
        setSubtitleUrl(object);
      } catch (reason) { if (!controller.signal.aborted) setSubtitleError(reason instanceof Error ? reason.message : "Subtitle loading failed"); }
      finally { if (!controller.signal.aborted) setSidecarChecked(true); }
    })();
    return () => { controller.abort(); if (object) URL.revokeObjectURL(object); };
  }, [item.id]);
  useEffect(() => {
    const list = ref.current?.textTracks;
    if (!list) return;
    const update = () => {
      const available = Array.from(list).map((track, index) => ({ track, index })).filter(({ track }) => track.kind === "subtitles" || track.kind === "captions");
      setTracks(available.map(({ track, index }) => ({ index, label: track.label || track.language || `Track ${index + 1}` })));
      const showing = available.find(({ track }) => track.mode === "showing");
      if (showing) subtitleChoiceMade.current = true;
      setSelectedTrack(showing ? String(showing.index) : "off");
    };
    list.addEventListener("addtrack", update); list.addEventListener("removetrack", update); list.addEventListener("change", update); update();
    return () => { list.removeEventListener("addtrack", update); list.removeEventListener("removetrack", update); list.removeEventListener("change", update); };
  }, [item.id]);
  useEffect(() => {
    if (!sidecarChecked || subtitleUrl || !embeddedTracks.length || subtitleChoiceMade.current) return;
    const list = ref.current?.textTracks;
    if (!list || Array.from(list).some((track) => track.mode === "showing")) return;
    const index = Array.from(list).findIndex((track) => track.label === embeddedTracks[0].label && (track.kind === "subtitles" || track.kind === "captions"));
    if (index >= 0) { subtitleChoiceMade.current = true; list[index].mode = "showing"; setSelectedTrack(String(index)); }
  }, [sidecarChecked, subtitleUrl, embeddedTracks, tracks]);
  const chooseTrack = (value: string) => { const list = ref.current?.textTracks; if (!list) return; subtitleChoiceMade.current = true; Array.from(list).forEach((track, index) => { if (track.kind === "subtitles" || track.kind === "captions") track.mode = value === String(index) ? "showing" : "disabled"; }); setSelectedTrack(value); };
  return <div className="modal-backdrop video-player-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}><section className="video-player-dialog" role="dialog" aria-modal="true" aria-labelledby="video-player-title"><div className="video-player-heading"><h2 id="video-player-title">{item.filename}</h2>{onCast && <button onClick={onCast}>Cast…</button>}<button aria-label="Close video player" onClick={onClose}>×</button></div>{loading && !error && <p role="status">Loading video…</p>}{error && <p className="error" role="alert">{error}</p>}{subtitleError && <p className="error" role="alert">{subtitleError}</p>}{embeddedNotice && <p role="status">{embeddedNotice}</p>}<video ref={ref} controls autoPlay playsInline preload="metadata" src={`/api/files/${item.id}/playback`} onCanPlay={() => setLoading(false)} onWaiting={() => setLoading(true)} onPlaying={() => setLoading(false)} onError={() => { setLoading(false); setError("Video could not be played. The format may be unsupported, the file may be damaged, or the vault may be locked."); }}>{subtitleUrl && <track kind="subtitles" label="Sidecar subtitles" srcLang="und" src={subtitleUrl} default onLoad={(event) => { const track = event.currentTarget.track; const list = ref.current?.textTracks; if (!subtitleChoiceMade.current && list && !Array.from(list).some((value) => value !== track && value.mode === "showing")) { subtitleChoiceMade.current = true; track.mode = "showing"; const index = Array.from(list).indexOf(track); if (index >= 0) setSelectedTrack(String(index)); } }} onError={() => setSubtitleError("The matching subtitle file could not be loaded as WebVTT.")} />}{embeddedTracks.map((track) => <track key={track.id} kind="subtitles" label={track.label} srcLang={track.language} src={track.url} />)}</video>{tracks.length > 0 && <label className="subtitle-selector">Subtitles <select value={selectedTrack} onChange={(event) => chooseTrack(event.target.value)}><option value="off">Off</option>{tracks.map((track) => <option key={track.index} value={track.index}>{track.label}</option>)}</select></label>}</section></div>;
}
function AudioPlayer({ item, onClose, onCast }: { item: Item; onClose: () => void; onCast?: () => void }) {
  const [url, setUrl] = useState("");
  const [loadError, setLoadError] = useState("");
  useEffect(() => {
    let live = true; let object = "";
    api(`/api/files/${item.id}/content`)
      .then((response) => response.blob())
      .then((blob) => {
        object = URL.createObjectURL(blob);
        if (live) setUrl(object);
      })
      .catch((reason) => { if (live) setLoadError(reason instanceof Error ? reason.message : "Audio loading failed"); });
    return () => { live = false; if (object) URL.revokeObjectURL(object); };
  }, [item.id]);
  return <div className="modal-backdrop audio-player-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}><section className="audio-player-dialog" role="dialog" aria-modal="true" aria-labelledby="audio-player-title"><button className="audio-close" title="Close" aria-label="Close audio player" onClick={onClose}>×</button><span className="audio-player-icon" aria-hidden="true">♪</span><h2 id="audio-player-title">{item.filename}</h2>{onCast && <button onClick={onCast}>Cast…</button>}<p>{item.encrypted ? "Decrypted in memory for playback" : "Audio playback"}</p>{loadError ? <p className="error">{loadError}</p> : url ? <audio controls autoPlay src={url} onError={() => setLoadError("This browser cannot play the audio format.")} /> : <div className="audio-loading"><span className="gallery-spinner" /><b>Decrypting audio…</b></div>}</section></div>;
}
function LightboxImage({ item }: { item: Item }) {
  const [full, setFull] = useState("");
  useEffect(() => {
    let live = true; let object = "";
    const path = item.hasContactSheet ? `/api/files/${item.id}/contact-sheet` : `/api/files/${item.id}/content`;
    api(path).then((response) => response.blob()).then((blob) => { object = URL.createObjectURL(blob); if (live) setFull(object); }).catch(() => {});
    return () => { live = false; if (object) URL.revokeObjectURL(object); };
  }, [item.id]);
  return <div className="lightbox-image"><AuthImage src={`/api/files/${item.id}/thumbnail`} alt="" />{full ? <img className="full" src={full} alt={item.filename} /> : <div className="image-loading"><span /><b>{item.hasContactSheet ? "Loading video contact sheet..." : "Loading full image..."}</b></div>}</div>;
}

function isVideoFile(file: File) {
  if (file.type.startsWith("video/")) return true;
  return ["mp4", "m4v", "mov", "webm", "ogv", "avi", "mkv"].includes(file.name.split(".").pop()?.toLowerCase() ?? "");
}

async function readVideoInfo(file: File) {
  const url = URL.createObjectURL(file);
  const video = document.createElement("video");
  video.preload = "metadata";
  try { const ready = mediaEvent(video, "loadedmetadata", 15_000); video.src = url; await ready; if (!video.videoWidth || !video.videoHeight || !Number.isFinite(video.duration) || video.duration <= 0) return null; return { width: video.videoWidth, height: video.videoHeight, duration_seconds: video.duration }; }
  finally { video.removeAttribute("src"); video.load(); URL.revokeObjectURL(url); }
}

async function createVideoPreview(file: File) {
  const url = URL.createObjectURL(file);
  const video = document.createElement("video");
  video.preload = "metadata";
  video.muted = true;
  video.src = url;
  try {
    await mediaEvent(video, "loadedmetadata", 15_000);
    if (!Number.isFinite(video.duration) || video.duration <= 0) throw new Error("Video duration unavailable");
    const sheet = document.createElement("canvas");
    const cellWidth = 320, cellHeight = 180;
    sheet.width = cellWidth * 4; sheet.height = cellHeight * 4;
    const context = sheet.getContext("2d");
    if (!context) throw new Error("Canvas unavailable");
    context.fillStyle = "#080a0d"; context.fillRect(0, 0, sheet.width, sheet.height);
    for (let index = 0; index < 16; index++) {
      video.currentTime = Math.max(0, Math.min(video.duration - 0.05, video.duration * (index + 1) / 17));
      await mediaEvent(video, "seeked", 10_000);
      drawVideoFrame(context, video, (index % 4) * cellWidth, Math.floor(index / 4) * cellHeight, cellWidth, cellHeight);
    }
    const thumb = document.createElement("canvas"); thumb.width = 640; thumb.height = 360;
    const thumbContext = thumb.getContext("2d");
    if (!thumbContext) throw new Error("Canvas unavailable");
    thumbContext.drawImage(sheet, 0, cellHeight * 2, cellWidth, cellHeight, 0, 0, thumb.width, thumb.height);
    return {
      thumbnail: await canvasBlob(thumb, .8),
      contactSheet: await canvasBlob(sheet, .78),
    };
  } finally {
    video.removeAttribute("src"); video.load(); URL.revokeObjectURL(url);
  }
}

function mediaEvent(target: HTMLVideoElement, event: string, timeout: number) {
  return new Promise<void>((resolve, reject) => {
    const timer = window.setTimeout(() => done(new Error(`Video ${event} timeout`)), timeout);
    const success = () => done(); const failure = () => done(new Error("Video decoding failed"));
    const done = (error?: Error) => { clearTimeout(timer); target.removeEventListener(event, success); target.removeEventListener("error", failure); error ? reject(error) : resolve(); };
    target.addEventListener(event, success, { once: true }); target.addEventListener("error", failure, { once: true });
  });
}

function drawVideoFrame(context: CanvasRenderingContext2D, video: HTMLVideoElement, x: number, y: number, width: number, height: number) {
  const scale = Math.min(width / video.videoWidth, height / video.videoHeight);
  const drawWidth = video.videoWidth * scale, drawHeight = video.videoHeight * scale;
  context.drawImage(video, x + (width - drawWidth) / 2, y + (height - drawHeight) / 2, drawWidth, drawHeight);
}

function canvasBlob(canvas: HTMLCanvasElement, quality: number) {
  return new Promise<Blob>((resolve, reject) => canvas.toBlob((blob) => blob ? resolve(blob) : reject(new Error("JPEG encoding failed")), "image/jpeg", quality));
}

createRoot(document.getElementById("root")!).render(<StrictMode><App /></StrictMode>);
