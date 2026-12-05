import { Api } from "../api"

// Starlight Streams: Starlight Mic. Sends this device's microphone to the pc: raw sound (16 bit,
// 48 kHz, mono) in 10 ms pieces over a web socket to the server, which passes it to the pc's
// Starlight program; that plays it into "Starlight Mic". No codec, no buffer that can grow: when the
// connection can't keep up, old sound is dropped instead of queued.

const RATE = 48_000
const PIECE = 480 // 10 ms
const MAX_QUEUED_BYTES = PIECE * 2 * 6 // 60 ms waiting to be sent: drop instead

// Copies the microphone's samples to the page (runs in the audio thread)
const WORKLET = `
class StarlightMic extends AudioWorkletProcessor {
    process(inputs) {
        const channel = inputs[0] && inputs[0][0]
        if (channel) this.port.postMessage(channel.slice(0))
        return true
    }
}
registerProcessor("starlight-mic", StarlightMic)
`

export class MicSender {
    private socket: WebSocket | null = null
    private context: AudioContext | null = null
    private media: MediaStream | null = null
    private piece = new Int16Array(PIECE)
    private filled = 0
    private muted = false
    private running = false
    private retryTimer: number | null = null

    constructor(private api: Api, private hostId: number) { }

    /// Starts (or keeps) sending. Asks the browser for the microphone the first time.
    async start() {
        if (this.running) {
            return
        }
        this.running = true
        try {
            this.media = await navigator.mediaDevices.getUserMedia({
                // Least delay: no echo cancellation (headphones), noise suppression and volume stay
                audio: { echoCancellation: false, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
            })
            this.setMuted(this.muted)

            this.context = new AudioContext({ sampleRate: RATE, latencyHint: "interactive" })
            const url = URL.createObjectURL(new Blob([WORKLET], { type: "application/javascript" }))
            await this.context.audioWorklet.addModule(url)
            URL.revokeObjectURL(url)
            const source = this.context.createMediaStreamSource(this.media)
            const node = new AudioWorkletNode(this.context, "starlight-mic")
            node.port.onmessage = event => this.onSamples(event.data as Float32Array)
            source.connect(node)
            // (not connected to the speakers: you don't hear yourself)
        } catch (e) {
            console.warn("Starlight Mic: no microphone", e)
            this.stop()
            throw e
        }
        this.connect()
    }

    stop() {
        this.running = false
        if (this.retryTimer != null) {
            window.clearTimeout(this.retryTimer)
            this.retryTimer = null
        }
        this.socket?.close()
        this.socket = null
        this.media?.getTracks().forEach(track => track.stop())
        this.media = null
        this.context?.close().catch(() => { })
        this.context = null
        this.filled = 0
    }

    /// Muted: silence is still sent (the pc then knows the connection is alive)
    setMuted(muted: boolean) {
        this.muted = muted
        this.media?.getAudioTracks().forEach(track => track.enabled = !muted)
    }

    isLive(): boolean {
        return this.running && !this.muted && this.socket?.readyState == WebSocket.OPEN && this.context?.state == "running"
    }

    /// Browsers start sound only after a click or key
    onUserInteraction() {
        if (this.context?.state == "suspended") {
            this.context.resume().catch(() => { })
        }
    }

    private connect() {
        if (!this.running) {
            return
        }
        const base = this.api.host_url.replace(/^http(s)?:/, "ws$1:")
        const socket = new WebSocket(`${base}/host/mic?host_id=${this.hostId}`)
        socket.binaryType = "arraybuffer"
        socket.onclose = () => {
            if (this.socket == socket && this.running) {
                // the pc restarted, the connection dropped, ...: again in 2 s
                this.retryTimer = window.setTimeout(() => this.connect(), 2000)
            }
        }
        this.socket = socket
    }

    private onSamples(samples: Float32Array) {
        for (let i = 0; i < samples.length; i++) {
            const sample = Math.max(-1, Math.min(1, samples[i]))
            this.piece[this.filled++] = sample < 0 ? sample * 0x8000 : sample * 0x7fff
            if (this.filled == PIECE) {
                this.filled = 0
                const socket = this.socket
                if (socket?.readyState == WebSocket.OPEN && socket.bufferedAmount < MAX_QUEUED_BYTES) {
                    socket.send(this.piece.slice(0).buffer)
                }
            }
        }
    }
}
