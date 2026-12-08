import { Api, fetchApi } from "../api"

// Starlight Streams: clipboard sync (text). What you copy on the pc lands on this device's clipboard
// and the other way round. Checked every 1.5 s while the stream is in front (browsers only allow the
// clipboard then). The browser asks once for permission to read the clipboard.

const EVERY_MS = 1500
const MAX_CHARS = 100_000

export class ClipboardSync {
    private timer: number | null = null
    /// The text both sides have (nothing is sent back and forth again)
    private last: string | null = null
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
            // The pc's clipboard to this device
            const response = await fetchApi(this.api, "/host/clipboard", "GET", {
                response: "ignore",
                query: { host_id: this.hostId },
            })
            const pc = response.ok ? await response.text() : null
            if (this.last == null) {
                // first look: what the pc has now isn't new. What was copied here before the
                // stream goes to the pc below
                this.last = pc ?? ""
            } else if (pc != null && pc != "" && pc != this.last && pc.length <= MAX_CHARS) {
                await navigator.clipboard.writeText(pc)
                this.last = pc
                return
            }

            // This device's clipboard to the pc
            if (!this.canRead) {
                return
            }
            let local: string
            try {
                local = await navigator.clipboard.readText()
            } catch (e) {
                // permission refused: only the pc to this device from now on
                if (e instanceof DOMException && e.name == "NotAllowedError" && document.hasFocus()) {
                    this.canRead = false
                }
                return
            }
            if (local != "" && local != this.last && local.length <= MAX_CHARS) {
                await fetchApi(this.api, "/host/clipboard", "POST", {
                    response: "ignore",
                    query: { host_id: this.hostId },
                    text: local,
                })
                this.last = local
            }
        } catch {
            // the pc's program is older or unreachable: try again next time
        } finally {
            this.busy = false
        }
    }
}
