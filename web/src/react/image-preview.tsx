import { Button, Link, Modal, buttonVariants } from "@heroui/react"
import { ChevronLeft, ChevronRight, Download, Image as ImageIcon, Maximize2, Minus, Plus, RotateCcw, X } from "lucide-react"
import { useRef, useState } from "react"
import { translate } from "./i18n"

export type PreviewImage = { src: string; label: string; filename?: string }

function Thumbnail({ src }: { src: string }) {
  const [failedSrc, setFailedSrc] = useState("")
  return failedSrc === src ? <ImageIcon size={17} aria-hidden="true" />
    : <img src={src} alt="" loading="lazy" decoding="async" onError={() => setFailedSrc(src)} />
}

export function ImagePreview({ src, label, openLabel = label, className, lazy = false, gallery, start = 0, summary = false }: {
  src: string; label: string; openLabel?: string; className?: string; lazy?: boolean;
  gallery?: readonly PreviewImage[]; start?: number; summary?: boolean
}) {
  const viewport = useRef<HTMLDivElement>(null)
  const drag = useRef<{ x: number; y: number; left: number; top: number } | null>(null)
  const [zoom, setZoom] = useState(1)
  const [open, setOpen] = useState(false)
  const [index, setIndex] = useState(start)
  const [failed, setFailed] = useState(false)
  const image = gallery?.[index] ?? { src, label }
  const canStep = (gallery?.length ?? 0) > 1
  function select(next: number) {
    setIndex(next)
    setFailed(false)
    setZoom(1)
    viewport.current?.scrollTo(0, 0)
  }
  function step(offset: number) {
    if (!gallery || !canStep) return
    select((index + offset + gallery.length) % gallery.length)
  }
  function show(next: number) {
    select(next)
    setOpen(true)
  }
  return <>
    {summary && gallery ? <div className="rw-gallery-strip rw-gallery-inline" role="group" aria-label={openLabel}>
      {gallery.map((item, position) => <Button key={`${item.src}:${position}`} variant="ghost" className="p-0" aria-label={item.label}
        render={props => <button {...props} title={item.label} />}
        onPress={() => show(position)}><Thumbnail src={item.src} /></Button>)}
    </div> : <Button variant="ghost" className={`rw-image-opener h-auto p-0 ${className ?? ""}`} aria-label={openLabel}
      onPress={() => show(start)}>
        <img src={src} alt={label} loading={lazy ? "lazy" : undefined} />
        <Maximize2 size={14} aria-hidden="true" />
    </Button>}
    <Modal.Backdrop isOpen={open} onOpenChange={setOpen} isDismissable={false}>
      <Modal.Container placement="center" size="cover"><Modal.Dialog className="rw-image-dialog min-h-0" aria-label={summary ? openLabel : image.label}
        render={props => <section {...props} onKeyDown={(event) => {
          if (!canStep || zoom !== 1 || (event.key !== "ArrowLeft" && event.key !== "ArrowRight")) return
          event.preventDefault()
          step(event.key === "ArrowLeft" ? -1 : 1)
        }} />}>
        <div className="rw-image-toolbar">
          <span aria-live="polite">{image.label}</span>
          {canStep && <>
            <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.previousImage")} onPress={() => step(-1)}><ChevronLeft size={18} /></Button>
            <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.nextImage")} onPress={() => step(1)}><ChevronRight size={18} /></Button>
          </>}
          {gallery && !failed && <Link className={buttonVariants({ size: "sm", variant: "ghost", isIconOnly: true })}
            href={image.src} download={image.filename ?? true} aria-label={translate("chat.downloadImage")}><Download size={17} /></Link>}
          <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.mermaidZoomOut")} isDisabled={zoom === 1} onPress={() => setZoom(Math.max(1, zoom / 1.5))}><Minus size={18} /></Button>
          <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.mermaidZoomIn")} isDisabled={failed || zoom >= 6} onPress={() => setZoom(Math.min(6, zoom * 1.5))}><Plus size={18} /></Button>
          <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.mermaidReset")} onPress={() => { setZoom(1); viewport.current?.scrollTo(0, 0) }}><RotateCcw size={17} /></Button>
          <Button size="sm" variant="ghost" isIconOnly aria-label={translate("chat.previewClose")} slot="close" autoFocus><X size={18} /></Button>
        </div>
        <div ref={viewport} className="rw-image-viewport min-h-0 flex-1" data-zoomed={zoom > 1 || undefined} tabIndex={0}
          onPointerDown={(event) => {
            if (zoom === 1 || event.pointerType === "touch" || event.button !== 0) return
            const element = event.currentTarget
            drag.current = { x: event.clientX, y: event.clientY, left: element.scrollLeft, top: element.scrollTop }
            element.setPointerCapture(event.pointerId)
          }}
          onPointerMove={(event) => {
            const start = drag.current
            if (start) event.currentTarget.scrollTo(start.left + start.x - event.clientX, start.top + start.y - event.clientY)
          }}
          onLostPointerCapture={() => { drag.current = null }}>
          {failed ? <p role="status" className="rw-muted">{translate("chat.imageUnavailable")}</p> :
          <img key={image.src} src={image.src} alt={image.label} draggable={false} onError={() => setFailed(true)}
            style={zoom === 1 ? undefined : { width: `${zoom * 100}%`, height: `${zoom * 100}%` }} />}
        </div>
        {summary && canStep && <div className="rw-gallery-strip">
          {gallery?.map((item, position) => <Button key={`${item.src}:${position}`} variant="ghost" className="min-w-0 p-0" aria-label={item.label}
            render={props => <button {...props} title={item.label} aria-pressed={position === index} />} onPress={() => select(position)}>
            <Thumbnail src={item.src} />
            <small>{position + 1}</small>
          </Button>)}
        </div>}
      </Modal.Dialog></Modal.Container>
    </Modal.Backdrop>
  </>
}
