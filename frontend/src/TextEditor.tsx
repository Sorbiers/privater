import { useMemo, useState } from "react";
import MDEditor from "@uiw/react-md-editor/nohighlight";
import rehypeSanitize from "rehype-sanitize";
import "./text-editor.css";

export type TextDocument = {
  filename: string;
  storageFilename: string;
  mime: string;
  encrypted: boolean;
  text: string;
};

type Props = {
  document: TextDocument;
  readOnly: boolean;
  saving: boolean;
  onClose: () => void;
  onSave: (text: string) => Promise<void>;
};

export function TextEditor({ document, readOnly, saving, onClose, onSave }: Props) {
  const [value, setValue] = useState(document.text);
  const extension = document.filename.split(".").pop()?.toLowerCase() ?? "";
  const isMarkdown = extension === "md";
  const jsonError = useMemo(() => {
    if (extension !== "json") return "";
    try { JSON.parse(value); return ""; }
    catch (reason) { return reason instanceof Error ? reason.message : "Invalid JSON"; }
  }, [extension, value]);
  const changed = value !== document.text;

  return <div className="text-editor-backdrop">
    <section className="text-editor-dialog" role="dialog" aria-modal="true" aria-labelledby="text-editor-title">
      <header>
        <div><h2 id="text-editor-title">{document.filename}</h2><small>{document.storageFilename} · {document.encrypted ? "Encrypted" : "Plain file"}</small></div>
        <div><button onClick={onClose}>Close</button><button className="primary" disabled={readOnly || saving || !changed || Boolean(jsonError)} onClick={() => onSave(value)}>{saving ? "Saving..." : "Save"}</button></div>
      </header>
      {jsonError && <p className="text-validation error">Invalid JSON: {jsonError}</p>}
      {!jsonError && extension === "json" && <p className="text-validation valid">Valid JSON</p>}
      <div className="text-editor-body" data-color-mode="dark">
        {isMarkdown
          ? <MDEditor value={value} onChange={(next) => setValue(next ?? "")} height="100%" visibleDragbar={false} preview="live" previewOptions={{ rehypePlugins: [rehypeSanitize] }} />
          : <textarea className="plain-text-editor" aria-label={`Edit ${document.filename}`} autoFocus spellCheck={extension === "txt"} readOnly={readOnly} value={value} onChange={(event) => setValue(event.target.value)} />}
      </div>
    </section>
  </div>;
}
