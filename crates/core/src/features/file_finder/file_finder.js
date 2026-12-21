const fileFinder = (() => {
    const imageSources = [
        "src", "data-src", "data-lazy-src", "data-original", "data-original-src",
    ];
    const imageSets = ["srcset", "data-srcset", "data-lazy-srcset"];

    function* srcsetUrls(value) {
        // A URL token can contain commas, including in data URLs.
        const candidate = /[,\t\n\f\r ]*([^\t\n\f\r ]+)/y;
        while (true) {
            const match = candidate.exec(value);
            if (!match) return;
            const url = match[1].replace(/,+$/, "");
            if (url) yield url;
            if (url !== match[1]) continue;

            // Skip descriptors up to the next separator outside parentheses.
            let parenthesized = false;
            while (candidate.lastIndex < value.length) {
                const char = value[candidate.lastIndex++];
                if (char === "," && !parenthesized) break;
                if (char === "(") parenthesized = true;
                if (char === ")") parenthesized = false;
            }
        }
    }

    const detectors = {
        images(document, add) {
            for (const image of document.images) {
                add(image.currentSrc);
                for (const attr of imageSources) add(image.getAttribute(attr));
            }
            for (const element of document.querySelectorAll("img, picture source")) {
                for (const attr of imageSets) {
                    for (const url of srcsetUrls(element.getAttribute(attr) ?? "")) add(url);
                }
            }
        },
    };

    function collect(document, options) {
        const urls = new Set();
        const base = document.baseURI;
        function add(raw) {
            if (!raw?.trim()) return;
            try {
                const url = new URL(raw, base);
                if (url.protocol === "https:" || url.protocol === "http:") urls.add(url.href);
            } catch {
                // Ignore an invalid candidate and keep scanning the document.
            }
        }
        for (const [type, detect] of Object.entries(detectors)) {
            if (options[type]) detect(document, add);
        }
        return [...urls];
    }

    return {
        collect,
        selectors: "img, source, base",
        attributes: [...imageSources, ...imageSets, "href", "sizes", "media", "type"],
    };
})();
