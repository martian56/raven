(function () {
    'use strict';

    var KEYWORDS = new Set(('and as break case class continue defer del elif else enum except false ' +
        'finally for from fun if impl import in is let match not or pass raise return self spawn ' +
        'super trait true try var while with yield None').split(' '));
    var BUILTIN_TYPES = new Set(['str', 'int', 'float', 'bool', 'list', 'dict', 'set']);

    function esc(text) {
        return text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
    }

    function span(kind, text) {
        return text ? '<span class="tok-' + kind + '">' + esc(text) + '</span>' : '';
    }

    function stringEnd(src, start) {
        var i = start + 1;
        while (i < src.length && src[i] !== '"') {
            i += src[i] === '\\' ? 2 : 1;
        }
        return Math.min(i + 1, src.length);
    }

    // A string can hold `${...}` with quotes inside it, so strings are scanned
    // by hand: the interpolated expression is emitted as code, not as string.
    function highlightString(src, start) {
        var out = '';
        var seg = start;
        var i = start + 1;
        while (i < src.length && src[i] !== '"') {
            if (src[i] === '\\') {
                i += 2;
            } else if (src[i] === '$' && src[i + 1] === '{') {
                out += span('str', src.slice(seg, i));
                var depth = 0;
                var k = i + 1;
                while (k < src.length) {
                    if (src[k] === '"') {
                        k = stringEnd(src, k);
                        continue;
                    }
                    if (src[k] === '{') depth++;
                    if (src[k] === '}' && --depth === 0) {
                        k++;
                        break;
                    }
                    k++;
                }
                out += span('interp', src.slice(i, k));
                seg = i = k;
            } else {
                i++;
            }
        }
        var end = Math.min(i + 1, src.length);
        return { html: out + span('str', src.slice(seg, end)), end: end };
    }

    function highlightRaven(src) {
        var out = '';
        var prev = '';
        var i = 0;
        while (i < src.length) {
            var c = src[i];
            var m;
            if (c === '/' && src[i + 1] === '/') {
                var eol = src.indexOf('\n', i);
                if (eol < 0) eol = src.length;
                out += span('com', src.slice(i, eol));
                i = eol;
            } else if (c === '"') {
                var s = highlightString(src, i);
                out += s.html;
                i = s.end;
            } else if ((m = /^[0-9][0-9_]*(?:\.[0-9]+)?/.exec(src.slice(i, i + 32)))) {
                out += span('num', m[0]);
                i += m[0].length;
            } else if ((m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(src.slice(i, i + 64)))) {
                var word = m[0];
                if (KEYWORDS.has(word)) out += span('kw', word);
                else if (prev === 'fun') out += span('def', word);
                else if (BUILTIN_TYPES.has(word) || /^[A-Z]/.test(word)) out += span('type', word);
                else out += esc(word);
                prev = word;
                i += word.length;
            } else {
                out += esc(c);
                i++;
            }
        }
        return out;
    }

    function highlightShell(src, isRepl) {
        return src.split('\n').map(function (line) {
            var m;
            if (isRepl && (m = /^(>>> |\.\.\. ?)(.*)$/.exec(line))) {
                return span('prompt', m[1]) + highlightRaven(m[2]);
            }
            if ((m = /^(\$ )(.*)$/.exec(line))) return span('prompt', m[1]) + span('cmd', m[2]);
            if (!isRepl && line[0] === '#') return span('com', line);
            return isRepl ? span('out', line) : esc(line);
        }).join('\n');
    }

    document.querySelectorAll('code[data-lang]').forEach(function (code) {
        var lang = code.dataset.lang;
        var src = code.textContent;
        code.innerHTML = lang === 'raven' ? highlightRaven(src) : highlightShell(src, lang === 'repl');
    });

    // Pointing at a note, or at its marker in the gutter, lights the line of
    // code it describes.
    var codeBody = document.querySelector('.showcase .code-body');
    if (codeBody) {
        var band = document.createElement('div');
        band.className = 'line-band';
        codeBody.insertBefore(band, codeBody.firstChild);
        var notes = Array.prototype.slice.call(document.querySelectorAll('.notes li[data-line]'));
        var marks = Array.prototype.slice.call(codeBody.querySelectorAll('.marks span'));
        var light = function (index, on) {
            notes[index].classList.toggle('is-on', on);
            band.classList.toggle('is-on', on);
            if (on) band.style.setProperty('--line', notes[index].dataset.line);
        };
        notes.forEach(function (note, i) {
            [note, marks[i]].forEach(function (el) {
                if (!el) return;
                el.addEventListener('mouseenter', function () { light(i, true); });
                el.addEventListener('mouseleave', function () { light(i, false); });
            });
        });
    }

    // The benchmark tables are the only place the numbers live. This marks the
    // fastest entry in each row and adds a column comparing Raven with the
    // baseline named in data-baseline.
    document.querySelectorAll('table.bench').forEach(function (table) {
        var heads = Array.prototype.slice.call(table.tHead.rows[0].cells);
        var names = heads.map(function (th) {
            return th.firstChild ? th.firstChild.textContent.trim() : '';
        });
        var subject = 1;
        var baseline = names.indexOf(table.dataset.baseline);
        var rows = Array.prototype.slice.call(table.tBodies[0].rows);

        if (baseline > 0) {
            var th = document.createElement('th');
            th.scope = 'col';
            th.className = 'delta';
            th.textContent = names[subject] + ' vs ' + names[baseline];
            table.tHead.rows[0].appendChild(th);
        }

        rows.forEach(function (row) {
            var cells = Array.prototype.slice.call(row.cells, 1);
            var values = cells.map(function (td) {
                return parseFloat(td.textContent);
            });
            var min = Math.min.apply(null, values);
            cells.forEach(function (td, i) {
                if (values[i] !== min) return;
                td.classList.add('is-fastest');
                td.innerHTML = '<span>' + esc(td.textContent.trim()) + '</span><span class="sr-only"> (fastest)</span>';
            });
            if (baseline > 0) {
                var ratio = values[subject - 1] / values[baseline - 1];
                var percent = Math.round(Math.abs(ratio - 1) * 100);
                var delta = document.createElement('td');
                delta.className = 'delta';
                delta.textContent = percent === 0 ? 'level' : percent + (ratio < 1 ? '% less time' : '% more time');
                row.appendChild(delta);
            }
        });

        if (rows.length < 2) return;
        var key = document.createElement('p');
        key.className = 'bench-key';
        key.innerHTML = '<span>Underlined</span> is the fastest in its row.';
        key.setAttribute('aria-hidden', 'true');
        table.parentElement.after(key);
    });

    // Tour tabs, following the WAI-ARIA tabs pattern.
    var tablist = document.querySelector('.tabs');
    if (tablist) {
        var tabs = Array.prototype.slice.call(tablist.querySelectorAll('[role="tab"]'));
        var select = function (tab, focus) {
            tabs.forEach(function (other) {
                var on = other === tab;
                other.setAttribute('aria-selected', on ? 'true' : 'false');
                other.tabIndex = on ? 0 : -1;
                document.getElementById(other.getAttribute('aria-controls')).hidden = !on;
            });
            if (focus) tab.focus();
        };
        tabs.forEach(function (tab, i) {
            tab.addEventListener('click', function () {
                select(tab, false);
            });
            tab.addEventListener('keydown', function (e) {
                var next = { ArrowDown: i + 1, ArrowRight: i + 1, ArrowUp: i - 1, ArrowLeft: i - 1, Home: 0, End: tabs.length - 1 }[e.key];
                if (next === undefined) return;
                e.preventDefault();
                select(tabs[(next + tabs.length) % tabs.length], true);
            });
        });
        select(tabs[0], false);
    }

    var toggle = document.querySelector('.nav-toggle');
    var nav = document.getElementById('site-nav');
    if (toggle && nav) {
        var setMenu = function (open) {
            nav.classList.toggle('is-open', open);
            toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
        };
        toggle.addEventListener('click', function () {
            setMenu(!nav.classList.contains('is-open'));
        });
        nav.addEventListener('click', function (e) {
            if (e.target.closest('a')) setMenu(false);
        });
        document.addEventListener('keydown', function (e) {
            if (e.key === 'Escape' && nav.classList.contains('is-open')) {
                setMenu(false);
                toggle.focus();
            }
        });
    }

    var ua = navigator.userAgent;
    var os = /Windows/.test(ua) ? 'windows' : /Linux/.test(ua) && !/Android/.test(ua) ? 'linux' : '';
    var yours = os && document.querySelector('.platform[data-os="' + os + '"]');
    if (yours) yours.classList.add('is-yours');

    if (navigator.clipboard && navigator.clipboard.writeText) {
        var status = document.createElement('span');
        status.className = 'sr-only';
        status.setAttribute('role', 'status');
        document.body.appendChild(status);

        document.querySelectorAll('#install .code').forEach(function (plate) {
            var code = plate.querySelector('code');
            var button = document.createElement('button');
            button.type = 'button';
            button.className = 'copy';
            button.textContent = 'Copy';
            button.addEventListener('click', function () {
                navigator.clipboard.writeText(code.textContent).then(function () {
                    button.textContent = 'Copied';
                    status.textContent = 'Copied to the clipboard';
                    setTimeout(function () {
                        button.textContent = 'Copy';
                        status.textContent = '';
                    }, 1600);
                });
            });
            plate.querySelector('.code-bar').appendChild(button);
        });
    }

    // The page ships with the last known version and links to the releases
    // page; a successful lookup swaps in the current tag and direct downloads.
    var DOWNLOAD_PREFIX = 'https://github.com/martian56/raven/releases/download/';
    fetch('https://api.github.com/repos/martian56/raven/releases/latest', {
        headers: { Accept: 'application/vnd.github+json' }
    }).then(function (response) {
        return response.ok ? response.json() : null;
    }).then(function (release) {
        if (!release) return;
        var version = document.getElementById('latest-release-version');
        if (version && typeof release.tag_name === 'string' && /^v[0-9][0-9A-Za-z.\-]*$/.test(release.tag_name)) {
            version.textContent = release.tag_name;
        }
        var assets = Array.isArray(release.assets) ? release.assets : [];
        document.querySelectorAll('a[data-asset]').forEach(function (link) {
            var asset = assets.find(function (a) {
                return typeof a.name === 'string' && a.name.endsWith(link.dataset.asset) &&
                    typeof a.browser_download_url === 'string' && a.browser_download_url.indexOf(DOWNLOAD_PREFIX) === 0;
            });
            if (!asset) return;
            link.href = asset.browser_download_url;
            if (asset.size > 0) {
                var size = document.createElement('small');
                size.textContent = Math.round(asset.size / 1048576) + ' MB';
                link.append(' ', size);
                link.title = asset.name;
            }
        });
    }).catch(function () {});
})();
