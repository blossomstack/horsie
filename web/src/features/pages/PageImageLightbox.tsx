import { useEffect } from "react";
import { Download, X } from "lucide-react";

export interface PageLightboxImage {
  url: string;
  alt: string;
  caption?: string;
}

interface PageImageLightboxProps {
  image: PageLightboxImage | null;
  onClose: () => void;
}

export function PageImageLightbox({ image, onClose }: PageImageLightboxProps) {
  useEffect(() => {
    if (!image) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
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
      aria-label={`Image preview: ${image.caption || image.alt}`}
      onClick={onClose}
      className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-black/80 p-4 backdrop-blur-xs"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="flex max-h-[90vh] max-w-[92vw] flex-col overflow-hidden rounded-2xl border border-white/15 bg-[#121318] text-white shadow-2xl"
      >
        <div className="flex items-center justify-between gap-4 border-b border-white/10 px-4 py-2.5">
          <span className="truncate text-[0.8125rem] font-medium text-white/95">
            {image.caption || image.alt || "Image preview"}
          </span>
          <div className="flex shrink-0 items-center gap-1.5">
            <a
              href={image.url}
              download
              className="inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-[0.75rem] font-medium text-white/85 transition-colors hover:bg-white/10 hover:text-white"
            >
              <Download className="h-3.5 w-3.5" />
              Download
            </a>
            <button
              type="button"
              onClick={onClose}
              aria-label="Close image preview"
              className="inline-flex h-7 w-7 items-center justify-center rounded-md text-white/75 transition-colors hover:bg-white/10 hover:text-white"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>
        <div className="flex items-center justify-center overflow-auto p-4">
          <img
            src={image.url}
            alt={image.alt}
            className="max-h-[76vh] max-w-[86vw] rounded-lg object-contain"
          />
        </div>
        {image.caption && (
          <div className="border-t border-white/10 px-4 py-2.5 text-center text-[0.78125rem] text-white/75">
            {image.caption}
          </div>
        )}
      </div>
    </div>
  );
}
