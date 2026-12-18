// Forced page breaks with nothing printed before or after them. wkhtmltopdf
// never starts or ends a document with a blank page; Chrome does, on a break
// before the first content (label sheets) or after the last (BoM overview).
// Those breaks are dropped. Returns how many.
(() => {
    const FORCED = new Set(['page', 'always', 'left', 'right', 'recto', 'verso']);
    const REPLACED = new Set(['IMG', 'SVG', 'CANVAS', 'VIDEO', 'IFRAME', 'OBJECT', 'EMBED',
                              'INPUT', 'TEXTAREA', 'SELECT', 'HR', 'BUTTON']);
    const range = document.createRange();
    const hasBox = (rects) => [...rects].some((r) => r.width > 0 && r.height > 0);
    const painted = (s) => ['Top', 'Right', 'Bottom', 'Left'].some(
            (side) => s['border' + side + 'Style'] !== 'none' && parseFloat(s['border' + side + 'Width']) > 0)
        || s.backgroundImage !== 'none'
        || !/^(transparent|rgba\(.*,\s*0\))$/.test(s.backgroundColor);
    const marks = [];
    const breaks = [];
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT, {
        acceptNode: (node) => node.nodeType === Node.ELEMENT_NODE && getComputedStyle(node).display === 'none'
            ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT,
    });
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        if (node.nodeType === Node.TEXT_NODE) {
            if (node.data.trim() && getComputedStyle(node.parentElement).visibility !== 'hidden') {
                range.selectNodeContents(node);
                if (hasBox(range.getClientRects())) {
                    marks.push(node);
                }
            }
            continue;
        }
        const style = getComputedStyle(node);
        if (FORCED.has(style.breakBefore) || FORCED.has(style.breakAfter)) {
            breaks.push([node, FORCED.has(style.breakBefore), FORCED.has(style.breakAfter)]);
        }
        if (style.visibility !== 'hidden' && hasBox(node.getClientRects())
                && (REPLACED.has(node.tagName.toUpperCase()) || painted(style))) {
            marks.push(node);
        }
    }
    const P = Node.DOCUMENT_POSITION_PRECEDING, F = Node.DOCUMENT_POSITION_FOLLOWING;
    const C = Node.DOCUMENT_POSITION_CONTAINS, IN = Node.DOCUMENT_POSITION_CONTAINED_BY;
    const any = (el, test) => marks.some((m) => m === el ? test(0, true) : test(el.compareDocumentPosition(m), false));
    let dropped = 0;
    for (const [el, before, after] of breaks) {
        // content above the element, its own content, content below it
        const above = any(el, (pos, self) => !self && (pos & P) && !(pos & C));
        const inside = any(el, (pos, self) => self || (pos & IN));
        const below = any(el, (pos, self) => !self && (pos & F) && !(pos & IN));
        if (before && !(above && (inside || below))) {
            el.style.setProperty('break-before', 'auto', 'important');
            dropped++;
        }
        if (after && !(below && (above || inside))) {
            el.style.setProperty('break-after', 'auto', 'important');
            dropped++;
        }
    }
    return dropped;
})()
