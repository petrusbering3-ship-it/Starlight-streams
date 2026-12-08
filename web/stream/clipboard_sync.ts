import { Api, fetchApi } from "../api"

// Starlight Streams: clipboard sync (text and images). What you copy on the pc lands on this device's
// clipboard and the other way round. Checked every 1.5 s while the stream is in front (browsers only
// allow the clipboard then). The browser asks once for permission to read the clipboard.
// The pc tells us a number that changes whenever its clipboard changes, so an image is only sent
// when something new was copied.

const EVERY_MS = 1500
const MAX_CHARS = 100_000
const MAX_IMAGE_BYTES = 20_000_000

export class ClipboardSync {
    private timer: number | null = null
    /// The pc's clipboard number we've already handled
    private lastSeq: string | null = null
    /// The text both sides have (nothing is sent back and forth again)
    private lastText: string | null = null
    /// The image both sides have (its key)
    private lastImage: string | null = null
    private busy = false
    private canRead = true

    constructor(private api: Api, private hostId: number) { }

    start() {
        if (this.timer == null) {
            this.timer = window.setInterval(() => this.check(), EVERY_MS)
        }
    }

    stop() {
        if (this.timer != null) {
            window.clearInterval(this.timer)
            this.timer = null
        }
    }

    private async check() {
        if (this.busy || document.visibilityState != "visible" || !document.hasFocus() || !navigator.clipboard) {
            return
        }
        this.busy = true
        try {
            if (await this.fromPc()) {
                return
            }
            await this.toPc()
        } catch {
            // the pc's program is older or unreachable: try again next time
        } finally {
            this.busy = false
        }
    }

    /// The pc's clipboard to this device. True when something was copied here.
    private async fromPc(): Promise<boolean> {
        const state = await this.getText("/host/clipboard/state")
        if (state == null) {
            // older pc program: text only
            const pc = await this.getText("/host/clipboard")
            if (this.lastText == null) {
                // first look: what the pc has now isn't new. What was copied here before the
                // stream goes to the pc below
                this.lastText = pc ?? ""
            } else if (pc != null && pc != "" && pc != this.lastText && pc.length <= MAX_CHARS) {
                await navigator.clipboard.writeText(pc)
                this.lastText = pc
                return true
            }
            return false
        }

        const [seq, kind] = state.split(" ")
        if (this.lastSeq == null || seq == this.lastSeq) {
            // first look: what the pc has now isn't new
            this.lastSeq = seq
            return false
        }
        this.lastSeq = seq

        if (kind == "image" && typeof ClipboardItem != "undefined") {
            const response = await fetchApi(this.api, "/host/clipboard/image", "GET", {
                response: "ignore",
                query: { host_id: this.hostId },
            })
            if (response.status != 200) {
                return false
            }
            const png = await response.blob()
            await navigator.clipboard.write([new ClipboardItem({ "image/png": png })])
            // the browser can store it a bit differently: remember what it has now, so it isn't sent back
            const local = await this.localImage()
            this.lastImage = local ? await imageKey(local) : null
            return true
        }
        if (kind == "text") {
            const pc = await this.getText("/host/clipboard")
            if (pc != null && pc != "" && pc != this.lastText && pc.length <= MAX_CHARS) {
                await navigator.clipboard.writeText(pc)
                this.lastText = pc
                return true
            }
        }
        return false
    }

    /// This device's clipboard to the pc
    private async toPc() {
        if (!this.canRead) {
            return
        }
        try {
            const image = await this.localImage()
            if (image) {
                const key = await imageKey(image)
                if (key != this.lastImage && image.size <= MAX_IMAGE_BYTES) {
                    const response = await fetchApi(this.api, "/host/clipboard/image", "POST", {
                        response: "ignore",
                        query: { host_id: this.hostId },
                        blob: image,
                    })
                    if (response.ok) {
                        this.lastImage = key
                        await this.skipOwnChange()
                    }
                }
                return
            }

            const local = await navigator.clipboard.readText()
            if (local != "" && local != this.lastText && local.length <= MAX_CHARS) {
                const response = await fetchApi(this.api, "/host/clipboard", "POST", {
                    response: "ignore",
                    query: { host_id: this.hostId },
                    text: local,
                })
                if (response.ok) {
                    this.lastText = local
                    await this.skipOwnChange()
                }
            }
        } catch (e) {
            // permission refused: only the pc to this device from now on
            if (e instanceof DOMException && e.name == "NotAllowedError" && document.hasFocus()) {
                this.canRead = false
            }
        }
    }

    /// The png on this device's clipboard, if there is one (and the browser can read images)
    private async localImage(): Promise<Blob | null> {
        if (!navigator.clipboard.read) {
            return null
        }
        const items = await navigator.clipboard.read()
        // text first (like on the pc): cells from a spreadsheet can come with a picture of them too
        const item = items.find(item => item.types.includes("image/png") && !item.types.includes("text/plain"))
        return item ? await item.getType("image/png") : null
    }

    /// We just changed the pc's clipboard: that change isn't new for us
    private async skipOwnChange() {
        const state = await this.getText("/host/clipboard/state")
        if (state != null) {
            this.lastSeq = state.split(" ")[0]
        }
    }

    /// null when the pc's program doesn't know this (older) or can't be reached
    private async getText(endpoint: string): Promise<string | null> {
        try {
            const response = await fetchApi(this.api, endpoint, "GET", {
                response: "ignore",
                query: { host_id: this.hostId },
            })
            return await response.text()
        } catch {
            return null
        }
    }
}

/// Tells images apart without hashing all of a big one: size and the start and end of the file
async function imageKey(blob: Blob): Promise<string> {
    const part = 64 * 1024
    const head = new Uint8Array(await blob.slice(0, part).arrayBuffer())
    const tail = new Uint8Array(await blob.slice(Math.max(part, blob.size - part)).arrayBuffer())
    let hash = 0x811c9dc5
    for (const bytes of [head, tail]) {
        for (let i = 0; i < bytes.length; i++) {
            hash = Math.imul(hash ^ bytes[i], 0x01000193)
        }
    }
    return `${blob.size}-${(hash >>> 0).toString(16)}`
}
