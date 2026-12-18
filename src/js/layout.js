// Header/footer builder, run in the shell document (the header document of the
// report emptied, its stylesheets kept). Port of report_chrome_pdf's
// layout.py: the same variants, the same wkhtmltopdf variables, the same
// scoped run of the inline scripts, done on the DOM instead of with lxml.
//
// spec.mode "measure": for each record, its header and footer on each kind of
//   page, laid out at the width they get on paper; returns their heights.
// spec.mode "overlay": one sheet per body page of spec.records
//   ([index, pages, offset] each) carrying that page's header and footer.
async (spec) => {
    const FIRST_ONLY = 'o_first_page_only', NOT_FIRST = 'o_not_first_page';
    const LAST_ONLY = 'o_last_page_only', NOT_LAST = 'o_not_last_page';
    const g = spec.geometry;
    const fmt = (v) => {
        const s = Number(v).toFixed(3).replace(/0+$/, '').replace(/\.$/, '');
        return s === '' || s === '-' || s === '-0' ? '0' : s;
    };
    const contentWidth = g.width - g.margin_left - g.margin_right;

    function nodes(html, id) {
        if (!html) {
            return [];
        }
        const container = new DOMParser().parseFromString(html, 'text/html').getElementById(id);
        return container ? [...container.children] : [];
    }
    const headers = nodes(spec.header, 'minimal_layout_report_headers');
    const footers = nodes(spec.footer, 'minimal_layout_report_footers');
    // one header for the whole document: every record gets it
    const pick = (list, i) => (!list.length ? null : i < list.length ? list[i] : list.length === 1 ? list[0] : null);

    const wrapperClass = (spec.body_class || '').split(/\s+/).filter((c) => c && c !== 'overflow-hidden').join(' ');
    function wrapper() {
        // stands for the <body> of the header document: its classes carry the
        // layout's paddings (o_css_margins)
        const w = document.createElement('div');
        w.className = wrapperClass;
        if (spec.body_dir) {
            w.setAttribute('dir', spec.body_dir);
        }
        w.style.overflow = 'visible';
        return w;
    }
    function element(cls, style) {
        const el = document.createElement('div');
        if (cls) {
            el.className = cls;
        }
        el.setAttribute('style', style);
        return el;
    }

    // A header/footer node for one kind of page: the elements meant for other
    // pages dropped, .page/.topage filled when known; its inline scripts taken
    // out, to run once the node is in place.
    function variant(node, first, last, page, pages) {
        const holder = document.createElement('div');
        holder.appendChild(document.importNode(node, true));
        const scripts = [];
        const drop = [];
        for (const el of holder.querySelectorAll('*')) {
            if (el.tagName === 'SCRIPT') {
                if (!el.getAttribute('src') && el.textContent.trim()) {
                    scripts.push(el.textContent);
                }
                drop.push(el);
                continue;
            }
            const cl = el.classList;
            if ((cl.contains(FIRST_ONLY) && !first) || (cl.contains(NOT_FIRST) && first)
                    || (cl.contains(LAST_ONLY) && !last) || (cl.contains(NOT_LAST) && last)) {
                drop.push(el);
            }
        }
        for (const el of drop) {
            el.remove();
        }
        const values = {
            page: page ? String(page) : '888', topage: pages ? String(pages) : '888',
            section: '', subsection: '', subsubsection: '',
        };
        for (const el of holder.querySelectorAll('*')) {
            for (const c of el.classList) {
                if (Object.prototype.hasOwnProperty.call(values, c)) {
                    el.textContent = values[c];
                    break;
                }
            }
        }
        return {nodes: [...holder.childNodes], scripts};
    }

    // What wkhtmltopdf gives every header/footer document in its query string.
    // sitepage/sitepages count within a record, page/topage across the print;
    // webpage ends like Odoo's body temp files (4th part = record index).
    function wkVars(index, page, pages, globalPage, globalPages) {
        const [date, time] = String(spec.now || '').split('T');
        const [y, m, d] = String(date || '').split('-');
        return {
            page: String(globalPage), frompage: '1', topage: String(globalPages),
            webpage: `/tmp/report.body.tmp.${index}.chrome.html`,
            section: '', subsection: '', subsubsection: '',
            sitepage: String(page), sitepages: String(pages), title: '', doctitle: '',
            date: date ? `${d}/${m}/${y}` : '', isodate: date || '', time: String(time || '').slice(0, 8),
        };
    }

    // Runs scripts with document, window and location standing for that one
    // page's header/footer document, as wkhtmltopdf runs them (some footers
    // hide totals and signatures on all but the last page).
    function run(scripts, scope, vars) {
        if (!scripts.length) {
            return;
        }
        const search = '?' + Object.keys(vars).map((k) => k + '=' + encodeURIComponent(vars[k])).join('&');
        const loc = {
            search, hash: '', pathname: '/header.html', protocol: 'https:', host: 'report.invalid',
            hostname: 'report.invalid', origin: 'https://report.invalid',
            href: 'https://report.invalid/header.html' + search, toString() { return this.href; },
        };
        const scoped = (target, extra) => new Proxy(target, {
            get(t, k) {
                if (k in extra) {
                    return extra[k];
                }
                const v = Reflect.get(t, k);
                return typeof v === 'function' ? v.bind(t) : v;
            },
        });
        const doc = scoped(document, {
            location: loc, body: scope, documentElement: scope,
            getElementsByClassName: (c) => scope.getElementsByClassName(c),
            getElementsByTagName: (n) => scope.getElementsByTagName(n),
            getElementById: (i) => scope.querySelector('#' + CSS.escape(String(i))),
            querySelector: (s) => scope.querySelector(s),
            querySelectorAll: (s) => scope.querySelectorAll(s),
        });
        const win = scoped(window, {document: doc, location: loc});
        for (const code of scripts) {
            try {
                (new Function('document', 'window', 'location', code)).call(win, doc, win, loc);
            } catch (e) {
                console.error('pdf-engine: header/footer script: ' + e);
            }
        }
    }

    function addStyle(css) {
        const style = document.createElement('style');
        style.textContent = css;
        document.head.appendChild(style);
    }

    async function settle() {
        const pending = [...document.images].filter((img) => !img.complete).map((img) => new Promise((resolve) => {
            img.addEventListener('load', resolve, {once: true});
            img.addEventListener('error', resolve, {once: true});
        }));
        await Promise.all(pending);
        await document.fonts.ready;
    }

    if (spec.mode === 'measure') {
        addStyle('html, body { margin: 0 !important; padding: 0 !important; height: auto !important;'
            + ' width: auto !important; max-width: none !important; }\n'
            + '.o_cpdf_box { display: flow-root; position: relative; }\n');
        const width = fmt(contentWidth / g.scale) + 'mm';
        const kinds = [[true, true], [true, false], [false, true], [false, false]];
        for (let index = 0; index < spec.count; index++) {
            for (const [part, node] of [['h', pick(headers, index)], ['f', pick(footers, index)]]) {
                if (!node) {
                    continue;
                }
                for (const [first, last] of kinds) {
                    // a page of that kind: 1/1, 1/2, 2/2 or 2/3
                    const pages = first && last ? 1 : first || last ? 2 : 3;
                    const page = first ? 1 : 2;
                    const v = variant(node, first, last);
                    const box = element('o_cpdf_box', `width:${width}`);
                    box.dataset.key = `${index}:${part}:${+first}${+last}`;
                    const w = wrapper();
                    w.append(...v.nodes);
                    box.appendChild(w);
                    document.body.appendChild(box);
                    run(v.scripts, box, wkVars(index, page, pages, page, pages));
                }
            }
        }
        await settle();
        // the lowest bottom edge of anything inside, absolutely positioned
        // elements included (some forms place their header blocks in mm)
        const heights = {};
        for (const box of document.querySelectorAll('.o_cpdf_box')) {
            const top = box.getBoundingClientRect().top;
            let bottom = box.getBoundingClientRect().bottom;
            for (const el of box.querySelectorAll('*')) {
                const r = el.getBoundingClientRect();
                if (r.width || r.height) {
                    bottom = Math.max(bottom, r.bottom);
                }
            }
            heights[box.dataset.key] = bottom - top;
        }
        return {heights, headers: headers.length, footers: footers.length};
    }

    // overlay: fixed mode puts header and footer where wkhtmltopdf does (header
    // top header_spacing above the body, footer top on the body's bottom edge,
    // both free to spill over the body); auto mode keeps the header top there
    // (never above the paper) and stands the footer on the paper's bottom edge.
    addStyle(`@page { size: ${fmt(g.width)}mm ${fmt(g.height)}mm !important; margin: 0 !important; }\n`
        + 'html, body { margin: 0 !important; padding: 0 !important; height: auto !important;'
        + ' width: auto !important; max-width: none !important; background: transparent !important; }\n'
        + `.o_cpdf_sheet { position: relative; width: ${fmt(g.width)}mm; height: ${fmt(g.height)}mm;`
        + ' overflow: hidden; break-after: page; }\n'
        + '.o_cpdf_sheet:last-child { break-after: auto; }\n'
        + `.o_cpdf_h, .o_cpdf_f { position: absolute; left: ${fmt(g.margin_left)}mm; width: ${fmt(contentWidth)}mm; }\n`);
    if (!headers.length && !footers.length) {
        return {sheets: 0, headers: 0, footers: 0};
    }
    const zoom = fmt(g.scale);
    const line = g.header_line ? 'border-bottom: 1px solid #000;' : '';
    const headerTop = g.margin_top - g.header_spacing;
    let sheets = 0;
    for (const [index, pages, offset] of spec.records) {
        const header = pick(headers, index), footer = pick(footers, index);
        for (let page = 1; page <= pages; page++) {
            const first = page === 1, last = page === pages;
            const vars = wkVars(index, page, pages, offset + page, spec.total);
            const sheet = element('o_cpdf_sheet', '');
            document.body.appendChild(sheet);
            if (header) {
                const top = g.auto ? Math.max(0, headerTop) : headerTop;
                const box = element('o_cpdf_h', `top:${fmt(top)}mm`);
                const zoomed = element('', `zoom:${zoom};${line}`);
                const w = wrapper();
                const v = variant(header, first, last, page, pages);
                w.append(...v.nodes);
                zoomed.appendChild(w);
                box.appendChild(zoomed);
                sheet.appendChild(box);
                run(v.scripts, box, vars);
            }
            if (footer) {
                const where = g.auto ? 'bottom:0' : `top:${fmt(g.height - g.margin_bottom)}mm`;
                const box = element('o_cpdf_f', where);
                const zoomed = element('', `zoom:${zoom}`);
                const w = wrapper();
                const v = variant(footer, first, last, page, pages);
                w.append(...v.nodes);
                zoomed.appendChild(w);
                box.appendChild(zoomed);
                sheet.appendChild(box);
                run(v.scripts, box, vars);
            }
            sheets++;
        }
    }
    await settle();
    return {sheets, headers: headers.length, footers: footers.length};
}
