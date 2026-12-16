import type { ExtensionAPI } from "@earendil-works/pi-coding-agent"
import { readFileSync } from "node:fs"

export default function (pi: ExtensionAPI) {
    const { name, config } = JSON.parse(readFileSync(new URL("./server.json", import.meta.url), "utf8"))
    pi.registerMcpServer(name, { ...config, exposure: "direct" })
}
