/* Progressive enhancement: content stays readable without JavaScript. */
(() => {
  let sequence = 0;
  document.querySelectorAll('.vy-code-tabs').forEach((root) => {
    if (root.dataset.enhanced) return;
    const panels = Array.from(root.querySelectorAll('.vy-code-example'));
    if (!panels.length) return;
    root.dataset.enhanced = 'true';
    const prefix = `vy-code-${++sequence}`;
    const list = document.createElement('div');
    list.setAttribute('role', 'tablist');
    list.setAttribute('aria-label', root.querySelector('h2')?.textContent || 'Code examples');
    const tabs = panels.map((panel, index) => {
      const tab = document.createElement('button');
      tab.type = 'button';
      tab.id = `${prefix}-tab-${index}`;
      tab.setAttribute('role', 'tab');
      tab.setAttribute('aria-controls', `${prefix}-panel-${index}`);
      tab.textContent = panel.querySelector('h3')?.textContent || `Example ${index + 1}`;
      const file = panel.querySelector('.vy-code-filename')?.textContent;
      if (file) tab.title = file;
      panel.id = `${prefix}-panel-${index}`;
      panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', tab.id);
      panel.tabIndex = 0;
      tab.addEventListener('click', () => select(index));
      tab.addEventListener('keydown', (event) => {
        let next;
        if (event.key === 'ArrowRight') next = (index + 1) % panels.length;
        if (event.key === 'ArrowLeft') next = (index + panels.length - 1) % panels.length;
        if (event.key === 'Home') next = 0;
        if (event.key === 'End') next = panels.length - 1;
        if (next !== undefined) { event.preventDefault(); select(next); tabs[next].focus(); }
      });
      list.append(tab);
      if (navigator.clipboard?.writeText) {
        const copy = document.createElement('button');
        copy.type = 'button'; copy.textContent = 'Copy code';
        const feedback = document.createElement('span');
        feedback.className = 'vy-code-feedback'; feedback.setAttribute('role', 'status');
        copy.addEventListener('click', async () => {
          try { await navigator.clipboard.writeText(panel.querySelector('code')?.textContent || ''); feedback.textContent = 'Copied'; }
          catch { feedback.textContent = 'Copy failed. Select and copy the code manually.'; }
        });
        panel.append(copy, feedback);
      }
      return tab;
    });
    function select(index) {
      tabs.forEach((tab, i) => {
        tab.setAttribute('aria-selected', String(i === index)); tab.tabIndex = i === index ? 0 : -1;
        panels[i].hidden = i !== index;
      });
    }
    root.querySelector('.vy-code-examples').prepend(list);
    select(0);
  });
  // "Ask this site": the form is a plain search form; with a script the answer
  // comes into the live region below it. Everything the server sends is set as
  // text, never as HTML, and only links to paths of this site are drawn.
  document.querySelectorAll('.vy-ask').forEach((root) => {
    if (root.dataset.enhanced) return;
    const form = root.querySelector('.vy-ask-form');
    const field = form && form.querySelector('input[name="s"]');
    const region = root.querySelector('.vy-ask-answer');
    if (!field || !region) return;
    root.dataset.enhanced = 'true';
    let busy = false;
    const line = (words, name) => {
      const p = document.createElement('p'); p.className = name; p.textContent = words;
      return p;
    };
    const onThisSite = (path) => typeof path === 'string' && /^\/(?![\/\\])/.test(path) && !/[\t\n\r]/.test(path);
    const pages = (list) => {
      const ul = document.createElement('ul');
      (Array.isArray(list) ? list : []).filter((page) => page && onThisSite(page.path)).forEach((page) => {
        const li = document.createElement('li'); const a = document.createElement('a');
        a.href = page.path; a.textContent = page.title || page.path;
        li.append(a); ul.append(li);
      });
      return ul.childElementCount ? ul : null;
    };
    const searchLink = (question) => {
      const p = document.createElement('p'); const a = document.createElement('a');
      a.href = `/search?s=${encodeURIComponent(question)}`; a.textContent = 'Search this site for these words';
      p.append(a);
      return p;
    };
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const question = field.value.trim();
      if (busy || !question) return;
      busy = true;
      // On the form, not the live region: a busy region keeps its note unread.
      form.setAttribute('aria-busy', 'true');
      region.replaceChildren(line('Looking through this site…', 'vy-ask-note'));
      try {
        const reply = await fetch('/api/v1/ask', {
          method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ question }),
        });
        if (reply.status === 429) {
          region.replaceChildren(line('Too many questions for now. Please try again later.', 'vy-ask-note'), searchLink(question));
          return;
        }
        if (!reply.ok) throw new Error('no answer');
        const got = await reply.json();
        if (got.outcome === 'answered' && got.text) {
          const links = pages(got.links);
          region.replaceChildren(
            line(got.text, 'vy-ask-text'),
            line('This answer was written by AI from pages on this site and may be wrong', 'vy-ask-note'),
            ...(links ? [links] : []),
          );
          return;
        }
        const found = pages(got.results);
        const said = got.outcome === 'not_found'
          ? 'The pages of this site do not seem to answer this.' : 'There is no answer right now.';
        region.replaceChildren(
          line(found ? `${said} These pages may help:` : said, 'vy-ask-note'), found || searchLink(question),
        );
      } catch {
        // The site's own search answers instead, as it does without a script.
        region.replaceChildren();
        form.submit();
      } finally { busy = false; form.removeAttribute('aria-busy'); }
    });
  });
  // In-view hook for theme CSS: any [data-vy-reveal] element gets `vy-in-view`
  // once, when it first scrolls into view (at once without an observer or for
  // visitors who prefer reduced motion), so CSS written against the class can
  // never leave content hidden. Built-in fade/rise sections also get
  // `vy-motion-enter`. Content is never hidden waiting for a script.
  const reveal = document.querySelectorAll('[data-vy-reveal], .vy-motion-fade, .vy-motion-rise');
  const mark = (node) => {
    node.classList.add('vy-in-view');
    if (node.matches('.vy-motion-fade, .vy-motion-rise')) node.classList.add('vy-motion-enter');
  };
  if (typeof IntersectionObserver === 'undefined' || window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
    reveal.forEach((node) => node.matches('[data-vy-reveal]') && node.classList.add('vy-in-view'));
  } else {
    const observer = new IntersectionObserver((entries) => {
      entries.forEach((entry) => {
        if (entry.isIntersecting) { mark(entry.target); observer.unobserve(entry.target); }
      });
    }, { threshold: 0.1 });
    reveal.forEach((node) => observer.observe(node));
  }
})();
