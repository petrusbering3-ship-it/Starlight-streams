import { Api, fetchApi } from "../api"

// Starlight Streams: notifications on this device while you're not looking at the stream tab.
// The pc's own notifications (Discord, Steam, ...) and Starlight's (stream ready, connection lost).

const EVERY_MS = 3000
/// More at once is a flood: the newest few
const MAX_AT_ONCE = 3

type PcNotification = { id: number, app: string, title: string, body: string }

/// Not looking at the stream: another tab, another window or minimized
function away(): boolean {
    return document.visibilityState != "visible" || !document.hasFocus()
}

/// Asks the browser once (needs a click or key first)
export function askNotificationPermission() {
    if ("Notification" in window && Notification.permission == "default") {
        Notification.requestPermission().catch(() => { })
    }
}

/// On the Stream button: asked there (not in fullscreen), so the browser shows the question.
/// Not when "Notifications" is turned off in the settings
export function askNotificationPermissionOnStart() {
    try {
        if (JSON.parse(localStorage.getItem("mlSettings") ?? "{}")?.notifications === false) {
            return
        }
    } catch {
        // storage might be unavailable
    }
    askNotificationPermission()
}

// The tab's title flashes "(2) Discord · Alex" until you're back (works even where notifications
// are blocked, e.g. by a school's settings)
let unread = 0
let latest = ""
let savedTitle = ""
let flashTimer: number | null = null

function flashTitle(text: string) {
    unread += 1
    latest = text
    if (flashTimer == null) {
        savedTitle = document.title
        let showing = false
        const flash = () => {
            showing = !showing
            document.title = showing ? `(${unread}) ${latest}` : savedTitle
        }
        flash()
        flashTimer = window.setInterval(flash, 1000)
    }
}

function stopFlashing() {
    if (flashTimer == null || away()) {
        return
    }
    window.clearInterval(flashTimer)
    flashTimer = null
    unread = 0
    document.title = savedTitle
}
document.addEventListener("visibilitychange", stopFlashing)
window.addEventListener("focus", stopFlashing)

/// A notification on this device, only while you're not looking at the stream
export function notifyAway(title: string, body: string, tag?: string) {
    if (!away()) {
        return
    }
    flashTitle(title)
    if (!("Notification" in window) || Notification.permission != "granted") {
        return
    }
    try {
        const notification = new Notification(title, { body, tag })
        notification.onclick = () => {
            window.focus()
            notification.close()
        }
    } catch {
        // some browsers only allow notifications from a service worker
    }
}

/// The pc's notifications, checked every 3 s (only new ones are shown)
export class PcNotifications {
    private timer: number | null = null
    private lastId: number | null = null
    private busy = false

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
        if (this.busy) {
            return
        }
        this.busy = true
        try {
            const list: PcNotification[] | { error: string } = await fetchApi(this.api, "/host/notifications", "GET", {
                query: { host_id: this.hostId },
            })
            if (!Array.isArray(list)) {
                console.warn("PC notifications:", list.error)
                return
            }
            const newest = Math.max(0, ...list.map(notification => notification.id))
            if (this.lastId == null) {
                // first look: what's already there isn't new
                this.lastId = newest
                return
            }
            const fresh = list.filter(notification => notification.id > this.lastId!)
            this.lastId = Math.max(this.lastId, newest)
            // (checked while you look too, so coming back doesn't show old ones)
            for (const notification of fresh.slice(0, MAX_AT_ONCE).reverse()) {
                notifyAway(`${notification.app} · ${notification.title}`, notification.body, `pc-${notification.id}`)
            }
        } catch {
            // the pc's program is older or unreachable: try again next time
        } finally {
            this.busy = false
        }
    }
}
