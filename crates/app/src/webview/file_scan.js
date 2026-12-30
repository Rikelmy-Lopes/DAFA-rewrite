(() => {
    // WebView2 installs this before page scripts. Capture the DOM operations used by
    // the native callback so replacing page globals cannot replace the collector.
    const call = Function.prototype.call.bind(Function.prototype.call);
    const descriptor = Object.getOwnPropertyDescriptor;
    const bare = (value) => setPrototypeOf(value, null);
    const setPrototypeOf = Object.setPrototypeOf;
    const stringify = JSON.stringify;
    const parseUrl = URL;
    const baseURI = descriptor(Node.prototype, "baseURI").get;
    const nodeType = descriptor(Node.prototype, "nodeType").get;
    const localName = descriptor(Element.prototype, "localName").get;
    const namespace = descriptor(Element.prototype, "namespaceURI").get;
    const parentElement = descriptor(Node.prototype, "parentElement").get;
    const currentSrc = descriptor(HTMLImageElement.prototype, "currentSrc").get;
    const href = descriptor(URL.prototype, "href").get;
    const pathname = descriptor(URL.prototype, "pathname").get;
    const protocol = descriptor(URL.prototype, "protocol").get;
    const frameCount = descriptor(window, "length")?.get;
    const makeWalker = Document.prototype.createTreeWalker;
    const nextNode = TreeWalker.prototype.nextNode;
    const getAttribute = Element.prototype.getAttribute;
    const exec = RegExp.prototype.exec;
    const slice = String.prototype.slice;
    const trim = String.prototype.trim;
    const seenHas = Set.prototype.has;
    const seenAdd = Set.prototype.add;
    const Seen = Set;
    const encoder = new TextEncoder();
    const encodeInto = TextEncoder.prototype.encodeInto;
    const Bytes = Uint8Array;
    const ownDocument = document;
    const sources = ["src", "data-src", "data-lazy-src", "data-original", "data-original-src"];
    const sets = ["srcset", "data-srcset", "data-lazy-srcset"];
    const filePattern = /\.(?:7z|aac|apk|apks|appimage|appx|appxbundle|arj|bat|bz2|cab|csv|deb|dmg|doc|docx|epub|exe|flac|gz|img|ipa|iso|lz|lz4|lzma|m4a|mobi|mp3|msi|msix|msixbundle|odp|ods|odt|ogg|opus|pdf|pkg|ppt|pptx|rar|rpm|rtf|sh|tar|tbz2|tgz|torrent|txt|txz|tzst|vhd|vhdx|vmdk|wav|wma|xapk|xls|xlsx|xz|zip|zst)$/i;
    const videoPattern = /\.(?:3g2|3gp|asf|avi|divx|f4v|flv|m2ts|m3u8|m4v|mkv|mov|mp4|mpd|mpeg|mpg|mts|ogv|rm|rmvb|ts|vob|webm|wmv)$/i;
    const maxNodes = 4096;
    const maxCandidates = 256;
    const maxUrls = 64;
    const maxInput = 4096;
    const maxUrlBytes = 8192 - 64; // Leave room for the JSON envelope.

    // Keep these bits in sync with DOM_GAPS in file_scan.rs.
    const inputLimit = 1;
    const candidateLimit = 2;
    const urlLimit = 4;
    const byteLimit = 8;
    const nodeLimit = 16;
    const frameLimit = 32;
    const frameInaccessible = 64;

    return function scan(images, files, videos, maxFrames, depth, walkFrames) {
        const urls = bare([]);
        const seen = new Seen();
        const buffer = new Bytes(maxUrlBytes);
        let nodes = 0;
        let candidates = 0;
        let size = 0;
        let gaps = 0;
        let stopped = false;

        // Resolve a candidate and add it if it fits the JSON reply budget in UTF-8 bytes.
        function add(raw, base, pattern) {
            if (!raw) return;
            if (raw.length > maxInput) {
                gaps |= inputLimit;
                return;
            }
            const input = call(trim, raw);
            if (!input) return;
            let url;
            try {
                url = new parseUrl(input, base);
            } catch {
                return;
            }
            const scheme = call(protocol, url);
            if (scheme !== "http:" && scheme !== "https:") return;
            if (pattern && !call(exec, pattern, call(pathname, url))) return;
            const value = call(href, url);
            if (call(seenHas, seen, value)) return;
            if (++candidates > maxCandidates) {
                gaps |= candidateLimit;
                stopped = true;
                return;
            }
            call(seenAdd, seen, value);
            if (urls.length >= maxUrls) {
                gaps |= urlLimit;
                return;
            }
            const quoted = stringify(value);
            const { read, written } = call(encodeInto, encoder, quoted, buffer);
            if (read !== quoted.length || size + written + 1 > maxUrlBytes) {
                gaps |= byteLimit;
                return;
            }
            size += written + 1;
            urls[urls.length] = value;
        }

        // Extract srcset URLs, preserving commas inside URL tokens and skipping descriptors.
        function addSet(value, base) {
            if (!value) return;
            if (value.length > maxInput) {
                gaps |= inputLimit;
                return;
            }
            const candidate = /[,\t\n\f\r ]*([^\t\n\f\r ]+)/y;
            while (!stopped) {
                const match = call(exec, candidate, value);
                if (!match) return;
                let end = match[1].length;
                while (end > 0 && match[1][end - 1] === ",") end--;
                add(call(slice, match[1], 0, end), base);
                if (end !== match[1].length) continue;
                let parenthesized = false;
                while (candidate.lastIndex < value.length) {
                    const char = value[candidate.lastIndex++];
                    if (char === "," && !parenthesized) break;
                    if (char === "(") parenthesized = true;
                    if (char === ")") parenthesized = false;
                }
            }
        }

        // Collect enabled URL types from one document within the scan's shared node budget.
        function collect(doc) {
            if ((!images && !files && !videos) || stopped) return;
            const base = call(baseURI, doc);
            if (base.length > maxInput) {
                gaps |= inputLimit;
                return;
            }
            const walker = call(makeWalker, doc, doc, 0xffffffff);
            while (!stopped) {
                const node = call(nextNode, walker);
                if (!node) return;
                if (++nodes > maxNodes) {
                    gaps |= nodeLimit;
                    stopped = true;
                    return;
                }
                if (call(nodeType, node) !== 1 ||
                    call(namespace, node) !== "http://www.w3.org/1999/xhtml") continue;
                const tag = call(localName, node);
                if (tag === "a") {
                    if (files || videos) {
                        const link = call(getAttribute, node, "href");
                        if (files) add(link, base, filePattern);
                        if (videos && !stopped) add(link, base, videoPattern);
                    }
                    continue;
                }
                const parent = tag === "source" ? call(parentElement, node) : null;
                if (videos && (tag === "video" || (parent && call(localName, parent) === "video"))) {
                    add(call(getAttribute, node, "src"), base, videoPattern);
                    continue;
                }
                if (tag === "img") {
                    if (!images) continue;
                    add(call(currentSrc, node), base);
                    for (let i = 0; i < sources.length && !stopped; i++) {
                        add(call(getAttribute, node, sources[i]), base);
                    }
                } else {
                    if (!parent || !images) continue;
                    if (call(localName, parent) !== "picture") continue;
                }
                for (let i = 0; i < sets.length && !stopped; i++) {
                    addSet(call(getAttribute, node, sets[i]), base);
                }
            }
        }

        collect(ownDocument);
        // WebKitGTK evaluates in the top frame's isolated world. Same-origin child
        // documents are reachable there; inaccessible documents count as missing.
        if (walkFrames && depth > 1) {
            const pending = [{ view: window, level: 1 }];
            for (let i = 0; i < pending.length && !stopped; i++) {
                const { view, level } = pending[i];
                try {
                    if (i !== 0) collect(view.document);
                    if (level >= depth) continue;
                    const count = view.length;
                    for (let j = 0; j < count; j++) {
                        if (pending.length === maxFrames) {
                            gaps |= frameLimit;
                            break;
                        }
                        pending.push({ view: view.frames[j], level: level + 1 });
                    }
                } catch {
                    gaps |= frameInaccessible;
                }
            }
        }
        const result = bare({ urls, gaps, children: null });
        if (!walkFrames && depth > 1 && frameCount) {
            result.children = call(frameCount, window);
        }
        return stringify(result);
    };
})()
