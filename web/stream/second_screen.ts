import { Api, fetchApi } from "../api"
import { getCurrentLanguage, getTranslations } from "../i18n"
import { el, icon } from "../icons"
import { getCachedDisplays } from "./display"

// Starlight Streams: another display of the pc as a small window in a corner of the stream (for
// example Discord on display 2 while playing on display 1). Screenshots about once a second, so it
// costs little bandwidth. Drag it to a corner, change its size, close it.

const UPDATE_MS = 1000
const SIZES = [260, 380, 520]
type Corner = "top-left" | "top-right" | "bottom-left" | "bottom-right"

type Saved = { display: number | null, corner: Corner, size: number }

export class SecondScreen {
    private root = el("div", "sl-pip")
    private head = el("div", "sl-pip-head")
    private label = el("span", "sl-label")
    private image = el("img", "sl-pip-img")
    private empty = el("span", "sl-pip-empty")
    private timer: number | null = null
    private loading = false
    private imageUrl: string | null = null
    private lastPicture = 0
    private state: Saved
    private listeners: Array<(display: number | null) => void> = []

    constructor(private api: Api, private hostId: number) {
        this.state = this.load()
        this.image.alt = ""
        this.image.draggable = false

        const size = el("button", "sl-pip-btn")
        size.type = "button"
        size.setAttribute("aria-label", getTranslations(getCurrentLanguage()).stream.pipSize)
        size.appendChild(icon("fullscreen"))
        size.addEventListener("click", () => {
            this.state.size = (this.state.size + 1) % SIZES.length
            this.save()
            this.layout()
        })
        const close = el("button", "sl-pip-btn")
        close.type = "button"
        close.setAttribute("aria-label", getTranslations(getCurrentLanguage()).stream.pipClose)
        close.appendChild(icon("close"))
        close.addEventListener("click", () => this.show(null))
        this.head.append(this.label, size, close)
        this.root.append(this.head, this.image, this.empty)
        this.root.hidden = true

        // Nothing here is for the pc (clicks, keys, wheel)
        for (const type of ["mousedown", "mouseup", "mousemove", "click", "wheel", "contextmenu", "touchstart", "touchmove", "touchend", "keydown", "keyup", "pointerdown", "pointerup"]) {
            this.root.addEventListener(type, event => event.stopPropagation())
        }
        this.enableDragging()
    }

    mount(parent: HTMLElement) {
        if (!this.root.isConnected) {
            parent.appendChild(this.root)
        }
        // Shown again after a reload or a new stream
        if (this.state.display != null) {
            this.show(this.state.display)
        }
    }

    getDisplay(): number | null {
        return this.state.display
    }

    addChangeListener(listener: (display: number | null) => void) {
        this.listeners.push(listener)
    }

    /// A display in the window, or null to close it
    show(display: number | null) {
        this.state.display = display
        this.save()
        for (const listener of this.listeners) {
            listener(display)
        }
        if (this.timer != null) {
            window.clearInterval(this.timer)
            this.timer = null
        }
        if (display == null) {
            this.root.hidden = true
            this.setImage(null)
            return
        }
        // Chosen before the stream was there: on the page now
        if (!this.root.isConnected) {
            document.body.appendChild(this.root)
        }
        const info = getCachedDisplays(this.hostId)?.find(cached => cached.index == display)
        const i = getTranslations(getCurrentLanguage())
        this.label.textContent = `${String(display).padStart(2, "0")} · ${info?.name || i.host.displayName(display)}`
        this.empty.textContent = i.stream.pipLoading
        this.empty.hidden = false
        this.image.hidden = true
        this.lastPicture = Date.now()
        this.root.hidden = false
        this.layout()
        this.refresh()
        this.timer = window.setInterval(() => this.refresh(), UPDATE_MS)
    }

    private refresh() {
        const display = this.state.display
        if (display == null || this.loading || document.visibilityState != "visible") {
            return
        }
        this.loading = true
        fetchApi(this.api, "/host/display-thumbnail", "GET", {
            response: "ignore",
            query: { host_id: this.hostId, index: display },
        }).then(response => response.ok ? response.blob() : null).then(blob => {
            if (blob && this.state.display == display) {
                this.setImage(URL.createObjectURL(blob))
                this.lastPicture = Date.now()
            } else if (Date.now() - this.lastPicture > 8000) {
                // No pictures: the pc's Starlight program can't take them (locked, or not Windows)
                this.empty.textContent = getTranslations(getCurrentLanguage()).stream.pipNoPicture
                this.empty.hidden = false
            }
        }).catch(() => { }).finally(() => this.loading = false)
    }

    private setImage(url: string | null) {
        const old = this.imageUrl
        this.imageUrl = url
        if (url) {
            this.image.src = url
            this.image.hidden = false
            this.empty.hidden = true
        } else {
            this.image.removeAttribute("src")
        }
        if (old) {
            // after the new one is shown
            window.setTimeout(() => URL.revokeObjectURL(old), 200)
        }
    }

    private layout() {
        const width = SIZES[this.state.size] ?? SIZES[0]
        this.root.style.width = `${Math.min(width, window.innerWidth - 32)}px`
        this.root.dataset.corner = this.state.corner
        this.root.style.removeProperty("left")
        this.root.style.removeProperty("top")
        this.root.style.removeProperty("transform")
    }

    /// Dragged anywhere, it settles in the nearest corner
    private enableDragging() {
        let start: { x: number, y: number, left: number, top: number } | null = null
        this.head.addEventListener("pointerdown", event => {
            if ((event.target as HTMLElement).closest("button")) {
                return
            }
            const rect = this.root.getBoundingClientRect()
            start = { x: event.clientX, y: event.clientY, left: rect.left, top: rect.top }
            this.head.setPointerCapture(event.pointerId)
            this.root.classList.add("is-dragging")
        })
        this.head.addEventListener("pointermove", event => {
            if (!start) {
                return
            }
            this.root.dataset.corner = ""
            this.root.style.left = `${start.left + event.clientX - start.x}px`
            this.root.style.top = `${start.top + event.clientY - start.y}px`
        })
        const end = (event: PointerEvent) => {
            if (!start) {
                return
            }
            start = null
            this.root.classList.remove("is-dragging")
            const rect = this.root.getBoundingClientRect()
            const right = rect.left + rect.width / 2 > window.innerWidth / 2
            const bottom = rect.top + rect.height / 2 > window.innerHeight / 2
            this.state.corner = `${bottom ? "bottom" : "top"}-${right ? "right" : "left"}` as Corner
            this.save()
            this.layout()
            try {
                this.head.releasePointerCapture(event.pointerId)
            } catch {
                // already released
            }
        }
        this.head.addEventListener("pointerup", end)
        this.head.addEventListener("pointercancel", end)
    }

    private load(): Saved {
        const fallback: Saved = { display: null, corner: "bottom-right", size: 0 }
        try {
            const saved = JSON.parse(localStorage.getItem(`starlight-second-screen-${this.hostId}`) ?? "null")
            return saved ? { ...fallback, ...saved } : fallback
        } catch {
            return fallback
        }
    }

    private save() {
        try {
            localStorage.setItem(`starlight-second-screen-${this.hostId}`, JSON.stringify(this.state))
        } catch {
            // storage might be unavailable
        }
    }
}
