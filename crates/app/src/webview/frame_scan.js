function installFrameScanner(fileFinder) {
    const bridge = window.chrome?.webview ?? window.webkit?.messageHandlers?.ipc;
    if (!bridge) return;

    const send = bridge.postMessage.bind(bridge);
    const report = (message) => send(JSON.stringify(message));
    const channel = "dafa:file-finder";
    const main = window === window.top;

    function scanFrame({ scan, frame, options }) {
        let urls = null;
        try {
            urls = fileFinder.collect(document, options);
        } catch {
            // A document failure should not discard other frames' results.
        }
        report({ kind: "frame", scan, frame, urls });
    }

    if (main) {
        window.__dafaFindFiles = (scan, options) => {
            // WindowProxy exposes frame indexes across origins. Each document
            // reads its own DOM and sends URLs directly over native IPC.
            const targets = [{ view: window, depth: 1 }];
            let partial = false;
            for (const { view, depth } of targets) {
                if (depth >= options.depth) break;
                try {
                    for (let i = 0; i < view.length; i++) {
                        const child = view.frames[i];
                        if (child) targets.push({ view: child, depth: depth + 1 });
                        else partial = true;
                    }
                } catch {
                    partial = true;
                }
            }
            for (let frame = 1; frame < targets.length; frame++) {
                try {
                    targets[frame].view.postMessage({ channel, scan, frame, options }, "*");
                } catch {
                    partial = true;
                }
            }
            report({ kind: "plan", scan, frames: targets.length, partial });
            scanFrame({ scan, frame: 0, options });
        };
    } else {
        window.addEventListener("message", (event) => {
            if (event.source === window.top && event.data?.channel === channel) {
                scanFrame(event.data);
            }
        });
    }

    let depth = 1;
    for (let view = window; view !== window.top; view = view.parent) depth++;
    let dirtyTimer;
    function dirty() {
        if (dirtyTimer !== undefined) return;
        dirtyTimer = setTimeout(() => {
            dirtyTimer = undefined;
            report({ kind: "dirty", depth });
        }, 100);
    }

    const watched = `${fileFinder.selectors}, iframe, frame`;
    function containsCandidate(node) {
        return node.nodeType === Node.ELEMENT_NODE &&
            (node.matches(watched) || node.querySelector(watched));
    }

    new MutationObserver((records) => {
        if (records.some((record) => record.type === "attributes"
            ? record.target.matches(watched)
            : [...record.addedNodes, ...record.removedNodes].some(containsCandidate))) dirty();
    }).observe(document, {
        subtree: true,
        childList: true,
        attributes: true,
        attributeFilter: [...fileFinder.attributes, "srcdoc"],
    });
    window.addEventListener("load", (event) => {
        if (event.target === document || event.target.matches?.(watched)) dirty();
    }, true);
    window.addEventListener("pageshow", dirty);
    window.addEventListener("popstate", dirty);
    window.navigation?.addEventListener("currententrychange", dirty);
    document.addEventListener("DOMContentLoaded", dirty);
    dirty();
}
