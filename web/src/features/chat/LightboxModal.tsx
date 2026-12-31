import { Download, X } from "lucide-react";
import { useEffect } from "react";
import type { LightboxImage } from "./types";

interface LightboxModalProps {
  image: LightboxImage | null;
  onClose: () => void;
}

export function LightboxModal({ image, onClose }: LightboxModalProps) {
  useEffect(() => {
    if (!image) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [image, onClose]);

  if (!image) return null;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={image.filename ? `Image preview: ${image.filename}` : "Image preview"}
      onClick={onClose}
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/80 p-4 backdrop-blur-xs"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="relative flex max-h-[90vh] max-w-[92vw] flex-col overflow-hidden rounded-xl border border-white/15 bg-[#111216] shadow-2xl"
      >
        <div className="flex items-center justify-between gap-4 border-b border-white/10 px-4 py-2.5 text-[0.78125rem] text-zinc-200">
          <span className="truncate font-medium">{image.filename ?? "Attachment"}</span>
          <div className="flex items-center gap-1.5">
            <a
              href={image.src}
              download={image.filename ?? "image"}
              className="inline-flex h-7 items-center gap-1 rounded-md px-2 text-[0.75rem] text-zinc-300 transition-colors hover:bg-white/10 hover:text-white"
              title="Download image"
            >
              <Download className="h-3.5 w-3.5" />
              <span>Save</span>
            </a>
            <button
              type="button"
              onClick={onClose}
              className="inline-flex h-7 w-7 items-center justify-center rounded-md text-zinc-300 transition-colors hover:bg-white/10 hover:text-white"
              aria-label="Close image preview"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>
        <div className="flex items-center justify-center overflow-auto bg-black/40 p-3">
          <img
            src={image.src}
            alt={image.filename ?? "Attachment preview"}
            className="max-h-[78vh] max-w-[86vw] rounded object-contain"
          />
        </div>
      </div>
    </div>
  );
}
