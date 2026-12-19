import { Api, fetchApi } from "../api"
import { QualityLevel } from "./quality_monitor"
import { StatValue } from "./stats"

// Starlight Streams: tells the server how the stream is going every few seconds, so Claude (the
// Claude connector, see src/api/mcp.rs) can see the ping, fps, bitrate and lost packets and fix
// the quality during the stream. The answer may carry a new quality from Claude.

const REPORT_INTERVAL_MS = 5000

export type ReportedState = {
    stats: Record<string, StatValue>
    quality: QualityLevel
    autoQuality: boolean
    codec: string
}

export class ClaudeReport {
    private timer: number | null = null
    private lastLost: number | null = null
    private lastReceived: number | null = null

    constructor(
        private api: Api,
        private hostId: number,
        /// null while there is no running stream
        private getState: () => Promise<ReportedState | null>,
        private onSetQuality: (change: Partial<QualityLevel>) => void,
    ) { }

    start() {
        if (this.timer == null) {
            this.timer = window.setInterval(() => this.report(), REPORT_INTERVAL_MS)
        }
    }

    private async report() {
        let state: ReportedState | null = null
        try {
            state = await this.getState()
        } catch {
            state = null
        }
        if (!state) {
            this.lastLost = null
            this.lastReceived = null
            return
        }

        // Lost packets since the last report, in percent (like the connection dot)
        let lossPercent: number | null = null
        const lost = state.stats.packetsLost
        const received = state.stats.packetsReceived
        if (typeof lost == "number" && typeof received == "number") {
            if (this.lastLost != null && this.lastReceived != null) {
                const newLost = Math.max(0, lost - this.lastLost)
                const newReceived = Math.max(0, received - this.lastReceived)
                lossPercent = newLost + newReceived > 0 ? Math.round(newLost / (newLost + newReceived) * 1000) / 10 : 0
            }
            this.lastLost = lost
            this.lastReceived = received
        }

        try {
            const answer = await fetchApi(this.api, "/host/stream-report", "POST", {
                json: {
                    host_id: this.hostId,
                    report: {
                        ...state,
                        lossPercent,
                        tabVisible: document.visibilityState == "visible",
                        browser: navigator.userAgent,
                    },
                },
            }) as { set_quality: Partial<QualityLevel> | null }
            if (answer.set_quality) {
                this.onSetQuality(answer.set_quality)
            }
        } catch {
            // An older server or no connection: try again next time
        }
    }
}
