import { ChangeEvent, DragEvent, StrictMode, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import "./styles.css";
import "./decrypt-failed.css";
import "./progress.css";
import "./action-menu.css";
import { TextDocument, TextEditor } from "./TextEditor";

type Status = { locked: boolean; readOnly: boolean; vaultName: string; folderTitle: string | null };
type Item = { id: string; filename: string; storageFilename: string; mime: string; size: number; importedMs: number; hasThumbnail: boolean; hasContactSheet: boolean; decryptionFailed: boolean; encrypted: boolean };
type Page = { items: Item[]; page: number; pageSize: number; total: number };
type ThumbnailSize = "S" | "M" | "L" | "XL" | "XXL";
type PageSizeMode = "auto" | 5 | 10 | 20 | 40 | 50;
type FolderPage = { path: string; parent: string | null; title: string | null; folders: { name: string; path: string; title: string | null }[] };
type ConflictPolicy = "rename" | "overwrite" | "skip";
type ConflictDecision = ConflictPolicy | "cancel";
type ConflictPrompt = { names: string[]; resolve: (decision: ConflictDecision) => void };
type UploadCandidate = { file: File; directory: string };
type FilenameDecision = "encrypt" | "visible" | "cancel";
type FilenamePrompt = { resolve: (decision: FilenameDecision) => void };

const launch = new URLSearchParams(location.search);
const incomingToken = launch.get("token");
if (incomingToken) {
  sessionStorage.setItem("privater-token", incomingToken);
  history.replaceState(null, "", location.pathname);
}
const token = sessionStorage.getItem("privater-token") ?? "";

async function api(path: string, init: RequestInit = {}) {
  const headers = new Headers(init.headers);
  headers.set("Authorization", `Bearer ${token}`);
  const response = await fetch(path, { ...init, headers, cache: "no-store" });
  if (!response.ok) throw new Error((await response.text()) || `Request failed (${response.status})`);
  return response;
}

const formatSize = (n: number) => n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`;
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

  useEffect(() => { loadStatus().catch((e: Error) => setError(e.message)); }, [loadStatus]);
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
  }, [audioItem, cursor, visuals.length, lightbox, pageData.items, toggle]);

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
          const preview = await createVideoPreview(file).catch(() => null);
          if (preview) {
            body.append("video_thumbnail", preview.thumbnail, file.name);
            body.append("video_contact_sheet", preview.contactSheet, file.name);
          }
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

  if (!token) return <main><section className="unlock-card"><h1>Invalid launch</h1><p>Start Privater from its CLI to create an authenticated session.</p></section></main>;
  if (!status || status.locked) return <main><section className="unlock-card" aria-labelledby="title"><div className="mark">P</div><p className="eyebrow">LOCAL ENCRYPTED GALLERY</p><h1 id="title">Unlock {status?.vaultName ?? "your vault"}</h1><p className="description">Your passphrase is never stored and cannot be recovered.</p><form onSubmit={(event) => { event.preventDefault(); unlock(); }}><label htmlFor="passphrase">Passphrase</label><div className="password-field"><input id="passphrase" type={showPassphrase ? "text" : "password"} autoFocus value={passphrase} onChange={(event) => setPassphrase(event.target.value)} /><button type="button" className="eye" title={showPassphrase ? "Hide passphrase" : "Show passphrase"} aria-label={showPassphrase ? "Hide passphrase" : "Show passphrase"} onClick={() => setShowPassphrase(!showPassphrase)}>{showPassphrase ? "◉" : "◎"}</button></div><button disabled={busy || !passphrase}>{busy ? "Unlocking..." : "Unlock vault"}</button></form>{error && <p className="error">{error}</p>}</section></main>;

  return <div className={`app thumbs-${thumbnailSize.toLowerCase()}`} aria-busy={filesLoading} onDragEnter={(event) => { event.preventDefault(); setDragging(true); }}>
    <header><div className="brand"><span className="mini-mark">P</span><div><strong>Privater</strong><small><span>{status.vaultName}</span><span aria-hidden="true"> · </span><button className="folder-title" disabled={status.readOnly} title={status.readOnly ? "Folder title" : "Double-click to edit folder title"} onDoubleClick={() => !status.readOnly && setFolderTitleDraft(status.folderTitle ?? "")}>{status.folderTitle ?? "Add title"}</button><span aria-hidden="true"> · </span><span>{pageData.total} files</span></small></div></div><div className="actions"><label className="button primary">Upload<input hidden multiple type="file" onChange={(event: ChangeEvent<HTMLInputElement>) => event.target.files && upload(event.target.files)} /></label><button onClick={openWorkingFolders}>Folder</button><button disabled={filesLoading} onClick={refreshFiles}>{filesLoading ? <><span className="button-spinner" aria-hidden="true" /> Refreshing...</> : "Refresh"}</button><button disabled={!selected.size} onClick={() => downloadMany(false)}>Download selected</button><button onClick={() => downloadMany(true)}>Download all</button><button disabled={!selected.size || status.readOnly || busy} onClick={() => openMoveFolders([...selected])}>Move selected</button><button className="danger" disabled={!selected.size || status.readOnly || busy} onClick={remove}>{busy && uploadStage.startsWith("Deleting") ? "Deleting..." : "Delete"}</button><button onClick={async () => { await api("/api/lock", { method: "POST" }); await loadStatus(); }}>Lock</button></div></header>
    <section className="toolbar"><label><input type="checkbox" checked={pageData.items.length > 0 && selected.size === pageData.items.length} onChange={(event) => setSelected(event.target.checked ? new Set(pageData.items.map((item) => item.id)) : new Set())} /> Select page</label><span>{selected.size} selected</span><input className="filter" type="search" value={filterText} onChange={(event) => setFilterText(event.target.value)} placeholder="Filter by filename..." aria-label="Filter by filename" /><label className="compact-label">Page size<select value={pageSizeMode} onChange={(event) => { const value = event.target.value === "auto" ? "auto" : Number(event.target.value) as PageSizeMode; sessionStorage.setItem("privater-page-size", String(value)); setPageSizeMode(value); setPage(1); }}><option value="auto">Auto ({autoPageSize})</option>{[5,10,20,40,50].map((size) => <option key={size} value={size}>{size}</option>)}</select></label><label className="compact-label">Thumbnail<select value={thumbnailSize} onChange={(event) => { const value = event.target.value as ThumbnailSize; sessionStorage.setItem("privater-thumbnail-size", value); setThumbnailSize(value); setPage(1); }}><option>S</option><option>M</option><option>L</option><option>XL</option><option>XXL</option></select></label><select aria-label="Sort files" value={sort} onChange={(event) => { setSort(event.target.value); setPage(1); }}><option value="name">Filename</option><option value="newest">Newest</option><option value="size">Largest</option><option value="type">Type</option></select></section>
    {error && <p className="banner error">{error}</p>}
    {!filesLoading && <section className="grid" ref={gridRef}>{pageData.items.map((item, index) => {
      const visualIndex = visuals.findIndex((visual) => visual.id === item.id);
      return <article key={item.id} data-index={index} className={`${selected.has(item.id) ? "selected" : ""} ${cursor === index ? "cursor" : ""}`} onClick={() => setCursor(index)}>
        {item.encrypted && <span className="encrypted-badge" title="Encrypted file" aria-label="Encrypted file">&#128274;</span>}
        {item.decryptionFailed ? <div className="preview non-image decrypt-failed" title="Decryption failed: wrong passphrase or salt, unsupported format, or damaged file"><span className="failed-file-icon" aria-label="Decryption failed">!</span></div> : item.mime.startsWith("image/") || item.hasContactSheet ? <button className="preview" title={`Open ${item.filename}`} onClick={() => setLightbox(visualIndex)}>{item.hasThumbnail ? <AuthImage src={`/api/files/${item.id}/thumbnail`} alt="" /> : <span className="file-icon">{item.mime.startsWith("video/") ? "VIDEO" : "IMAGE"}</span>}</button> : item.mime.startsWith("audio/") ? <button className="preview non-image audio-preview" title={`Play ${item.filename}`} onClick={() => setAudioItem(item)}><span className="audio-icon" aria-hidden="true">♪</span><span>Play audio</span></button> : isEditableText(item.filename) ? <button className="preview non-image" title={`Open ${item.filename}`} onClick={() => openText(item)}><span className="file-icon">{item.filename.split(".").pop()?.slice(0, 4).toUpperCase()}</span></button> : <div className="preview non-image" aria-label={`${item.filename}, use the download button to download`}><span className="file-icon">{item.filename.split(".").pop()?.slice(0, 4).toUpperCase() || "FILE"}</span></div>}
        <div className="meta"><input aria-label={`Select ${item.filename}`} type="checkbox" checked={selected.has(item.id)} onChange={() => toggle(item.id)} /><div><strong title={item.filename === item.storageFilename ? item.filename : `${item.filename} (${item.storageFilename})`}>{item.filename}</strong><small>{item.decryptionFailed ? "Decryption failed" : formatSize(item.size)}</small></div><details className="file-menu" onClick={(event) => event.stopPropagation()}><summary title={`Actions for ${item.filename}`} aria-label={`Actions for ${item.filename}`}>⋮</summary><div>{item.mime.startsWith("audio/") && <button disabled={item.decryptionFailed} onClick={() => setAudioItem(item)}>Play</button>}{isEditableText(item.filename) && <button disabled={item.decryptionFailed} onClick={() => openText(item)}>{status.readOnly ? "View" : "Edit"}</button>}<button disabled={item.decryptionFailed} onClick={() => openBlob(`/api/files/${item.id}/download`, item.filename)}>Download</button><button disabled={status.readOnly || item.decryptionFailed || busy} onClick={() => transformFile(item)}>{item.encrypted ? "Decrypt" : "Encrypt"}</button><button disabled={status.readOnly} onClick={() => openMoveFolders([item.id])}>Move to…</button></div></details></div>
      </article>;
    })}</section>}
    {filesLoading && <section className="gallery-loading" role="status" aria-live="polite"><span className="gallery-spinner" aria-hidden="true" /><h2>Loading encrypted files...</h2><p>Reading and authenticating vault metadata</p></section>}
    {!filesLoading && !pageData.items.length && <section className="empty"><h2>{query ? "No matching files" : "Your vault is empty"}</h2><p>{query ? "Try a different filename filter." : "Drop files here or use Upload. Only encrypted .enc containers will be saved."}</p></section>}
    {!filesLoading && <footer><button disabled={page <= 1} onClick={() => setPage(page - 1)}>Previous</button><nav className="pages" aria-label="Pages">{pageNumbers.map((number, index) => <span key={number}>{index > 0 && number - pageNumbers[index - 1] > 1 && <i>…</i>}<button className={number === page ? "current" : ""} aria-current={number === page ? "page" : undefined} onClick={() => setPage(number)}>{number}</button></span>)}</nav><button disabled={page >= totalPages} onClick={() => setPage(page + 1)}>Next</button></footer>}
    {dragging && <div className="drop" onDragOver={(event) => event.preventDefault()} onDragLeave={() => setDragging(false)} onDrop={(event: DragEvent) => { event.preventDefault(); void handleDrop(event.dataTransfer); }}><div><strong>Drop files or folders to encrypt</strong><span>Folder structure is preserved · plaintext is never stored in the vault</span></div></div>}
    {lightbox !== null && visuals[lightbox] && <div className="lightbox" role="dialog" aria-modal="true" aria-label={visuals[lightbox].filename}><button className="close" onClick={() => setLightbox(null)}>×</button><button className="nav prev" onClick={() => setLightbox((lightbox - 1 + visuals.length) % visuals.length)}>‹</button><LightboxImage key={visuals[lightbox].id} item={visuals[lightbox]} /><button className="nav next" onClick={() => setLightbox((lightbox + 1) % visuals.length)}>›</button><p>{visuals[lightbox].filename} ({visuals[lightbox].storageFilename})</p></div>}
    {audioItem && <AudioPlayer key={audioItem.id} item={audioItem} onClose={() => setAudioItem(null)} />}
    {filenamePrompt && <div className="modal-backdrop"><section className="conflict-dialog filename-dialog" role="dialog" aria-modal="true" aria-labelledby="filename-choice-title"><h2 id="filename-choice-title">Encrypt filenames?</h2><p>Choose how files in this dropped batch are named on disk. Original filenames always remain encrypted inside each container.</p><div><button onClick={() => { filenamePrompt.resolve("cancel"); setFilenamePrompt(null); }}>Cancel</button><button onClick={() => { filenamePrompt.resolve("visible"); setFilenamePrompt(null); }}>Keep filenames visible</button><button className="primary" onClick={() => { filenamePrompt.resolve("encrypt"); setFilenamePrompt(null); }}>Encrypt filenames</button></div></section></div>}
    {conflictPrompt && <div className="modal-backdrop"><section className="conflict-dialog" role="dialog" aria-modal="true" aria-labelledby="conflict-title"><h2 id="conflict-title">Files already exist</h2><p>{conflictPrompt.names.length} uploaded filename{conflictPrompt.names.length === 1 ? "" : "s"} already exist in this vault.</p><ul>{conflictPrompt.names.slice(0, 6).map((name) => <li key={name} title={name}>{name}</li>)}{conflictPrompt.names.length > 6 && <li>and {conflictPrompt.names.length - 6} more...</li>}</ul><div><button onClick={() => { conflictPrompt.resolve("cancel"); setConflictPrompt(null); }}>Cancel</button><button onClick={() => { conflictPrompt.resolve("skip"); setConflictPrompt(null); }}>Skip</button><button onClick={() => { conflictPrompt.resolve("rename"); setConflictPrompt(null); }}>Rename new files</button><button className="danger primary-danger" onClick={() => { conflictPrompt.resolve("overwrite"); setConflictPrompt(null); }}>Rewrite existing files</button></div></section></div>}
    {folderDialog && <div className="modal-backdrop"><section className="folder-dialog" role="dialog" aria-modal="true" aria-labelledby="folder-title"><h2 id="folder-title">{moveIds ? `Move ${moveIds.length} file${moveIds.length === 1 ? "" : "s"} to` : "Choose working folder"}</h2><p className="folder-path">/{folderDialog.path}{folderDialog.title && <strong> · {folderDialog.title}</strong>}</p><div className="folder-list">{folderDialog.parent !== null && <button onClick={() => openFolders(folderDialog.parent ?? "")}>Parent folder</button>}{folderDialog.folders.map((folder) => <button key={folder.path} onClick={() => openFolders(folder.path)}><span>Folder: {folder.name}</span>{folder.title && <strong>{folder.title}</strong>}</button>)}{!folderDialog.folders.length && <p>No subfolders</p>}</div><div className="dialog-actions"><button disabled={status.readOnly || busy} onClick={() => setNewFolderName("")}>New folder</button><span className="dialog-spacer" /><button onClick={() => { setFolderDialog(null); setMoveIds(null); }}>Cancel</button><button className="primary" onClick={() => moveIds ? moveFiles(folderDialog.path) : chooseFolder(folderDialog.path)}>{moveIds ? "Move here" : "Use this folder"}</button></div></section></div>}
    {newFolderName !== null && folderDialog && <div className="modal-backdrop nested-modal"><form className="folder-title-dialog" role="dialog" aria-modal="true" aria-labelledby="new-folder-title" onSubmit={(event) => { event.preventDefault(); void createFolder(); }}><h2 id="new-folder-title">New folder</h2><p>Create inside /{folderDialog.path}</p><label htmlFor="new-folder-input">Folder name</label><input id="new-folder-input" autoFocus maxLength={200} value={newFolderName} onChange={(event) => setNewFolderName(event.target.value)} placeholder="New folder" /><div className="dialog-actions"><button type="button" onClick={() => setNewFolderName(null)}>Cancel</button><button className="primary" disabled={busy || !newFolderName.trim()}>Create</button></div></form></div>}
    {folderTitleDraft !== null && <div className="modal-backdrop"><form className="folder-title-dialog" role="dialog" aria-modal="true" aria-labelledby="folder-title-edit" onSubmit={(event) => { event.preventDefault(); void saveFolderTitle(); }}><h2 id="folder-title-edit">Edit folder title</h2><p>Folder: {status.vaultName}</p><label htmlFor="folder-title-input">Title</label><input id="folder-title-input" autoFocus maxLength={200} value={folderTitleDraft} onChange={(event) => setFolderTitleDraft(event.target.value)} placeholder="Optional folder title" /><div className="dialog-actions"><button type="button" onClick={() => setFolderTitleDraft(null)}>Cancel</button><button className="primary" disabled={busy}>Save</button></div></form></div>}
    {busy && <div className="busy upload-status"><div><strong>{uploadProgress === null ? (uploadStage || "Working securely...") : uploadStage}</strong>{uploadProgress !== null && <span>{uploadProgress}%</span>}</div>{uploadProgress !== null && <progress max="100" value={uploadProgress} />}</div>}
    {textEditor && <TextEditor document={textEditor.document} readOnly={status.readOnly} saving={busy} onClose={() => setTextEditor(null)} onSave={saveText} />}
  </div>;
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

function AuthImage({ src, alt }: { src: string; alt: string }) {
  const [url, setUrl] = useState("");
  useEffect(() => {
    let live = true; let object = ""; setUrl("");
    api(src).then((response) => response.blob()).then((blob) => { object = URL.createObjectURL(blob); if (live) setUrl(object); }).catch(() => {});
    return () => { live = false; if (object) URL.revokeObjectURL(object); };
  }, [src]);
  return url ? <img src={url} alt={alt} /> : <span className="skeleton" />;
}

function AudioPlayer({ item, onClose }: { item: Item; onClose: () => void }) {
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
  return <div className="modal-backdrop audio-player-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}><section className="audio-player-dialog" role="dialog" aria-modal="true" aria-labelledby="audio-player-title"><button className="audio-close" title="Close" aria-label="Close audio player" onClick={onClose}>×</button><span className="audio-player-icon" aria-hidden="true">♪</span><h2 id="audio-player-title">{item.filename}</h2><p>{item.encrypted ? "Decrypted in memory for playback" : "Audio playback"}</p>{loadError ? <p className="error">{loadError}</p> : url ? <audio controls autoPlay src={url} onError={() => setLoadError("This browser cannot play the audio format.")} /> : <div className="audio-loading"><span className="gallery-spinner" /><b>Decrypting audio…</b></div>}</section></div>;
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
