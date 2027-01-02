const escapeHtml = (value) =>
  String(value).replace(
    /[&<>"']/g,
    (c) =>
      ({
        '&': '&amp;',
        '<': '&lt;',
        '>': '&gt;',
        '"': '&quot;',
        "'": '&#39;',
      })[c],
  );

/**
 * Simple inline icons for Google Workspace products, keyed by the server
 * title the backend resolves from the MCP hostname.
 */
const PRODUCT_ICONS = {
  Gmail:
    '<path stroke-linecap="round" stroke-linejoin="round" d="M21.75 6.75v10.5a2.25 2.25 0 01-2.25 2.25h-15a2.25 2.25 0 01-2.25-2.25V6.75m19.5 0A2.25 2.25 0 0019.5 4.5h-15a2.25 2.25 0 00-2.25 2.25m19.5 0v.243a2.25 2.25 0 01-1.07 1.916l-7.5 4.615a2.25 2.25 0 01-2.36 0L3.32 8.91a2.25 2.25 0 01-1.07-1.916V6.75" />',
  'Google Calendar':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M6.75 3v2.25M17.25 3v2.25M3 18.75V7.5a2.25 2.25 0 012.25-2.25h13.5A2.25 2.25 0 0121 7.5v11.25m-18 0A2.25 2.25 0 005.25 21h13.5A2.25 2.25 0 0021 18.75m-18 0v-7.5A2.25 2.25 0 015.25 9h13.5A2.25 2.25 0 0121 11.25v7.5" />',
  'Google Drive':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M12 3.75L3.75 18h16.5L12 3.75zM8.25 18l3.75-6.75L15.75 18" />',
  'Google Docs':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M19.5 14.25v-2.625a3.375 3.375 0 00-3.375-3.375h-1.5A1.125 1.125 0 0113.5 7.125v-1.5a3.375 3.375 0 00-3.375-3.375H8.25m0 12.75h7.5m-7.5 3H12M10.5 2.25H5.625c-.621 0-1.125.504-1.125 1.125v17.25c0 .621.504 1.125 1.125 1.125h12.75c.621 0 1.125-.504 1.125-1.125V11.25a9 9 0 00-9-9z" />',
  'Google Sheets':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M3.75 5.25h16.5v13.5H3.75zM3.75 9.75h16.5M3.75 14.25h16.5M9 5.25v13.5M15 5.25v13.5" />',
  'Google Slides':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M3.75 4.5h16.5v11.25H3.75zM8.25 20.25L12 15.75l3.75 4.5" />',
  'Google Chat':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M8.625 12a.375.375 0 11-.75 0 .375.375 0 01.75 0zm4.125 0a.375.375 0 11-.75 0 .375.375 0 01.75 0zm4.125 0a.375.375 0 11-.75 0 .375.375 0 01.75 0zM21 12c0 4.556-4.03 8.25-9 8.25a9.764 9.764 0 01-2.555-.337A5.972 5.972 0 015.41 20.97a5.969 5.969 0 01-.474-.065 4.48 4.48 0 00.978-2.025c.09-.457-.133-.901-.467-1.226C3.93 16.178 3 14.189 3 12c0-4.556 4.03-8.25 9-8.25s9 3.694 9 8.25z" />',
  'Google Tasks':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M4.5 12.75l6 6 9-13.5" />',
  'Google Contacts':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M15.75 6a3.75 3.75 0 11-7.5 0 3.75 3.75 0 017.5 0zM4.5 20.25a7.5 7.5 0 0115 0" />',
  'Google Workspace':
    '<path stroke-linecap="round" stroke-linejoin="round" d="M3.75 3.75h6v6h-6zM14.25 3.75h6v6h-6zM3.75 14.25h6v6h-6zM14.25 14.25h6v6h-6z" />',
};

const DEFAULT_PRODUCT_ICON =
  '<path stroke-linecap="round" stroke-linejoin="round" d="M9 12.75L11.25 15 15 9.75m-3-7.036A11.959 11.959 0 013.598 6 11.99 11.99 0 003 9.749c0 5.592 3.824 10.29 9 11.623 5.176-1.332 9-6.03 9-11.622 0-1.31-.21-2.571-.598-3.751h-.152c-3.196 0-6.1-1.248-8.25-3.285z" />';

const productIcon = (server) => PRODUCT_ICONS[server] || DEFAULT_PRODUCT_ICON;

/**
 * Render Markdown while escaping raw HTML, so server-provided approval
 * messages can't inject markup into the prompt.
 */
const renderSafeMarkdown = (text) => {
  const renderer = new marked.Renderer();
  renderer.html = ({ text: raw }) => escapeHtml(raw);
  const textRenderer = new marked.TextRenderer();
  textRenderer.html = ({ text: raw }) => escapeHtml(raw);
  return marked.parse(text, { breaks: true, renderer, textRenderer });
};

/**
 * <approval-prompt> — asks the user to approve or deny each tool call the
 * server paused on, or to answer a server-driven MCP form elicitation.
 *
 * For tool-call approvals it posts per-call decisions to the session's
 * approval endpoint. A single pending call collapses to one Approve/Deny pair;
 * multiple calls get per-call controls plus Approve all and Submit decisions.
 *
 * For MCP elicitations it renders the server's Markdown message, question, and
 * one-click choice buttons, and posts the selected choice to the same endpoint.
 *
 * @attr {string} approval-id - id from the stream's `approval_request` event
 * @attr {string} session-id - chat session id
 * @attr {string} reason - why the calls need approval (rendered as markdown)
 * @attr {string} tool-calls - JSON array of pending tool calls
 * @attr {string} elicitation - JSON form elicitation from an MCP server
 * @attr {string} resolved - "approved" | "denied" | "mixed" | "expired" once settled
 */
class ApprovalPrompt extends HTMLElement {
  static observedAttributes = [
    'approval-id',
    'session-id',
    'reason',
    'tool-calls',
    'elicitation',
    'resolved',
  ];

  #initialized = false;
  #pending = false;
  #settled = false;
  #decisions = new Map();

  connectedCallback() {
    this.render();
  }

  attributeChangedCallback() {
    if (this.#initialized) this.render();
  }

  get toolCalls() {
    try {
      return JSON.parse(this.getAttribute('tool-calls') || '[]');
    } catch (error) {
      console.error('Invalid tool-calls attribute:', error);
      return [];
    }
  }

  get elicitation() {
    const raw = this.getAttribute('elicitation');
    if (!raw) return null;
    try {
      return JSON.parse(raw);
    } catch (error) {
      console.error('Invalid elicitation attribute:', error);
      return null;
    }
  }

  allDecided() {
    return this.toolCalls.every((call) => this.#decisions.has(call.id));
  }

  render() {
    this.#initialized = true;

    const resolved = this.getAttribute('resolved');
    if (resolved) {
      if (!this.#settled) {
        this.#settled = true;
        this.dispatchEvent(new CustomEvent('approval-settled'));
      }
      this.remove();
      return;
    }

    const elicitation = this.elicitation;
    if (elicitation) {
      this.renderElicitation(elicitation);
      return;
    }

    const reasonText = this.getAttribute('reason') || '';
    let reasonHtml;
    try {
      reasonHtml = marked.parse(reasonText, { breaks: true });
    } catch (error) {
      console.error('Invalid approval reason markdown:', error);
      reasonHtml = `<p>${escapeHtml(reasonText)}</p>`;
    }

    const buttonBase =
      'inline-flex items-center justify-center rounded-[12px] px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed';
    const selectedRing = 'ring-2 ring-ink ring-offset-2 ring-offset-mist';
    const disabled = this.#pending ? 'disabled' : '';
    const toolCalls = this.toolCalls;
    const singleCall = toolCalls.length === 1;
    const calls = toolCalls
      .map((call) => {
        const id = call.id || '';
        const decision = this.#decisions.get(id);
        const approveSelected = decision === true;
        const denySelected = decision === false;
        const controls = singleCall
          ? ''
          : `<div class="mt-2 flex gap-2">
              <button data-decision="approve" data-call-id="${escapeHtml(id)}" type="button" aria-pressed="${approveSelected}" class="${buttonBase} bg-teal-strong text-white hover:bg-teal ${approveSelected ? selectedRing : ''}" ${disabled}>Approve</button>
              <button data-decision="deny" data-call-id="${escapeHtml(id)}" type="button" aria-pressed="${denySelected}" class="${buttonBase} bg-mist text-ink hover:bg-line ${denySelected ? selectedRing : ''}" ${disabled}>Deny</button>
            </div>`;
        return `
          <li class="rounded-lg border border-line bg-mist p-2" data-tool-call-id="${escapeHtml(id)}">
            <div class="text-sm font-semibold text-ink">${escapeHtml(call.function?.name || '')}</div>
            <pre class="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-all text-xs text-muted">${escapeHtml(call.function?.arguments || '')}</pre>
            ${controls}
          </li>`;
      })
      .join('');

    const submitDisabled = this.#pending || !this.allDecided();
    const footer = singleCall
      ? `
          <div class="mt-4 flex gap-2">
            <button data-decision="approve" data-call-id="${escapeHtml(toolCalls[0].id || '')}" type="button" class="${buttonBase} bg-teal-strong text-white hover:bg-teal" ${disabled}>Approve</button>
            <button data-decision="deny" data-call-id="${escapeHtml(toolCalls[0].id || '')}" type="button" class="${buttonBase} bg-mist text-ink hover:bg-line" ${disabled}>Deny</button>
          </div>`
      : `
          <div class="mt-4 flex items-center gap-3">
            <button data-submit type="button" class="inline-flex items-center justify-center rounded-[12px] bg-teal-strong px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-teal disabled:cursor-not-allowed disabled:opacity-50" ${submitDisabled ? 'disabled' : ''}>Submit decisions</button>
            <button data-approve-all type="button" class="${buttonBase} bg-teal-tint text-teal-strong hover:bg-teal hover:text-white" ${disabled}>Approve all</button>
            <span class="text-xs text-muted">Choose Approve or Deny for each tool call.</span>
          </div>`;

    this.innerHTML = `
      <div class="mb-4 flex justify-start">
        <div class="w-full rounded-bubble border border-amber-ink bg-card p-4 text-body md:p-6">
          <div class="text-sm font-bold text-amber-ink">Approval required</div>
          <div class="markdown mt-1 text-sm text-body">${reasonHtml}</div>
          <ul class="mt-3 space-y-2">${calls}</ul>
          ${footer}
        </div>
      </div>
    `;

    for (const button of this.querySelectorAll('[data-decision]')) {
      button.addEventListener('click', () => {
        if (this.#pending || this.hasAttribute('resolved')) return;
        this.#decisions.set(
          button.dataset.callId,
          button.dataset.decision === 'approve',
        );
        if (singleCall) {
          this.submit();
        } else {
          this.render();
        }
      });
    }
    this.querySelector('[data-approve-all]')?.addEventListener('click', () => {
      if (this.#pending || this.hasAttribute('resolved')) return;
      for (const call of toolCalls) {
        this.#decisions.set(call.id, true);
      }
      this.submit();
    });
    this.querySelector('[data-submit]')?.addEventListener('click', () =>
      this.submit(),
    );
  }

  renderElicitation(elicitation) {
    const messageText = elicitation.message || '';
    let messageHtml;
    try {
      messageHtml = renderSafeMarkdown(messageText);
    } catch (error) {
      console.error('Invalid elicitation message markdown:', error);
      messageHtml = `<p>${escapeHtml(messageText)}</p>`;
    }

    const buttonBase =
      'inline-flex items-center justify-center rounded-[12px] px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed';
    const primaryButton =
      'inline-flex items-center justify-center rounded-[12px] bg-teal-strong px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-teal disabled:cursor-not-allowed disabled:opacity-50';
    const disabled = this.#pending ? 'disabled' : '';
    const choices = Array.isArray(elicitation.choices)
      ? elicitation.choices
      : [];

    const deny =
      choices.find((choice) => choice.value === 'DENY_ONCE') ||
      choices.find((choice) => String(choice.value).startsWith('DENY'));
    const primaryAllow =
      choices.find((choice) => choice.value === 'ALLOW_ONCE') ||
      choices.find(
        (choice) => choice !== deny && String(choice.value).startsWith('ALLOW'),
      ) ||
      choices.find((choice) => choice !== deny);
    const extraAllows = choices.filter(
      (choice) =>
        choice !== deny &&
        choice !== primaryAllow &&
        String(choice.value).startsWith('ALLOW'),
    );
    const otherChoices = choices.filter(
      (choice) =>
        choice !== deny &&
        choice !== primaryAllow &&
        !String(choice.value).startsWith('ALLOW'),
    );

    const choiceButton = (choice, classes) =>
      `<button data-choice="${escapeHtml(choice.value)}" type="button" class="${classes}" ${disabled}>${escapeHtml(choice.label || choice.value)}</button>`;

    let actions = '';
    if (choices.length === 0) {
      actions = `<button data-cancel type="button" class="${buttonBase} bg-mist text-ink hover:bg-line" ${disabled}>Cancel</button>`;
    } else if (
      deny &&
      primaryAllow &&
      extraAllows.length === 0 &&
      otherChoices.length === 0
    ) {
      // Two choices: Don't allow and Allow once, side by side. Each click
      // submits immediately.
      actions = `
        ${choiceButton(deny, `${buttonBase} bg-mist text-ink hover:bg-line`)}
        ${choiceButton(primaryAllow, primaryButton)}`;
    } else if (deny && primaryAllow) {
      // Multiple allow scopes: Don't allow plus an Allow once split button
      // whose menu exposes the persistent allow options.
      const menuItems = [...extraAllows, ...otherChoices]
        .map(
          (choice) =>
            `<button data-choice="${escapeHtml(choice.value)}" type="button" class="block w-full whitespace-nowrap px-3 py-1.5 text-left text-xs text-ink hover:bg-mist disabled:opacity-50" ${disabled}>${escapeHtml(choice.label || choice.value)}</button>`,
        )
        .join('');
      const primarySplitButton =
        'inline-flex items-center justify-center rounded-l-[12px] bg-teal-strong px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-teal disabled:cursor-not-allowed disabled:opacity-50';
      actions = `
        ${choiceButton(deny, `${buttonBase} bg-mist text-ink hover:bg-line`)}
        <div class="relative inline-flex">
          ${choiceButton(primaryAllow, primarySplitButton)}
          <button data-menu-toggle type="button" aria-haspopup="menu" aria-expanded="false" class="inline-flex items-center justify-center rounded-r-[12px] border-l border-white/30 bg-teal-strong px-2 py-2 text-white transition-colors hover:bg-teal disabled:cursor-not-allowed disabled:opacity-50" ${disabled}>
            <svg class="h-4 w-4" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path fill-rule="evenodd" d="M5.23 7.21a.75.75 0 011.06.02L10 11.168l3.71-3.938a.75.75 0 111.08 1.04l-4.25 4.5a.75.75 0 01-1.08 0l-4.25-4.5a.75.75 0 01.02-1.06z" clip-rule="evenodd"/></svg>
          </button>
          <div data-menu role="menu" class="absolute right-0 top-full z-10 mt-1 hidden min-w-max rounded-lg border border-line bg-card py-1 shadow-lg">${menuItems}</div>
        </div>`;
    } else {
      // Generic server form: render every offered choice as its own button.
      actions = choices
        .map((choice) =>
          choice === deny
            ? choiceButton(
                choice,
                `${buttonBase} bg-mist text-ink hover:bg-line`,
              )
            : choiceButton(
                choice,
                `${buttonBase} bg-teal-strong text-white hover:bg-teal`,
              ),
        )
        .join('');
    }

    const serverName = elicitation.server || 'MCP';
    const server = escapeHtml(serverName);
    const tool = escapeHtml(elicitation.tool || '');
    const title = escapeHtml(elicitation.title || 'Approve this action?');

    this.innerHTML = `
      <div class="mb-4 flex justify-start">
        <div class="w-full rounded-bubble border border-amber-ink bg-card p-4 text-body md:p-6">
          <div class="flex flex-wrap items-center gap-2 text-sm">
            <span class="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-teal-tint text-teal-strong">
              <svg class="h-4 w-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">${productIcon(serverName)}</svg>
            </span>
            <span class="font-bold text-amber-ink">Approval required</span>
            <span class="text-muted">·</span>
            <span class="font-semibold text-ink">${server}</span>
            <code class="rounded bg-mist px-1.5 py-0.5 text-xs text-muted">${tool}</code>
          </div>
          <div class="markdown mt-2 text-sm text-body">${messageHtml}</div>
          <div class="mt-4 text-sm font-semibold text-ink">${title}</div>
          <div class="mt-3 flex flex-wrap items-center gap-2">${actions}</div>
        </div>
      </div>
    `;

    for (const button of this.querySelectorAll('[data-choice]')) {
      button.addEventListener('click', () => {
        if (this.#pending || this.hasAttribute('resolved')) return;
        this.submitChoice(button.dataset.choice);
      });
    }
    this.querySelector('[data-cancel]')?.addEventListener('click', () => {
      if (this.#pending || this.hasAttribute('resolved')) return;
      this.submitChoice(null);
    });
    this.querySelector('[data-menu-toggle]')?.addEventListener(
      'click',
      (event) => {
        if (this.#pending || this.hasAttribute('resolved')) return;
        const menu = this.querySelector('[data-menu]');
        const toggle = event.currentTarget;
        if (!menu) return;
        const open = menu.classList.toggle('hidden') === false;
        toggle.setAttribute('aria-expanded', String(open));
      },
    );
  }

  async submitChoice(choice) {
    if (this.#pending || this.hasAttribute('resolved')) return;
    this.#pending = true;
    this.render();

    const approvalId = this.getAttribute('approval-id');
    const sessionId = this.getAttribute('session-id');
    const payload = choice
      ? { approval_id: approvalId, choice }
      : { approval_id: approvalId, cancelled: true };

    try {
      const response = await fetch(
        `/api/chat/${encodeURIComponent(sessionId)}/approval`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        },
      );
      if (response.status === 404) {
        // The server restarted, the turn ended, or another tab answered first
        // and the stream already settled this prompt.
        if (!this.hasAttribute('resolved')) {
          this.setAttribute('resolved', 'expired');
        }
        return;
      }
      if (!response.ok) {
        throw new Error(`HTTP error! status: ${response.status}`);
      }
      const value = String(choice || '');
      const resolved = value.startsWith('ALLOW')
        ? 'approved'
        : value.startsWith('DENY')
          ? 'denied'
          : 'cancelled';
      this.setAttribute('resolved', resolved);
    } catch (error) {
      console.error('Failed to answer approval:', error);
      this.#pending = false;
      this.render();
    }
  }

  async submit() {
    if (this.#pending || this.hasAttribute('resolved') || !this.allDecided())
      return;
    this.#pending = true;
    this.render();

    const approvalId = this.getAttribute('approval-id');
    const sessionId = this.getAttribute('session-id');
    const decisions = Object.fromEntries(
      this.toolCalls.map((call) => [
        call.id,
        this.#decisions.get(call.id) === true,
      ]),
    );

    try {
      const response = await fetch(
        `/api/chat/${encodeURIComponent(sessionId)}/approval`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            approval_id: approvalId,
            decisions,
          }),
        },
      );
      if (response.status === 404) {
        // The server restarted, the turn ended, or another tab answered first
        // and the stream already settled this prompt.
        if (!this.hasAttribute('resolved')) {
          this.setAttribute('resolved', 'expired');
        }
        return;
      }
      if (!response.ok) {
        throw new Error(`HTTP error! status: ${response.status}`);
      }
      const values = Object.values(decisions);
      const allApproved = values.length > 0 && values.every(Boolean);
      const allDenied = values.every((value) => !value);
      this.setAttribute(
        'resolved',
        allApproved ? 'approved' : allDenied ? 'denied' : 'mixed',
      );
    } catch (error) {
      console.error('Failed to answer approval:', error);
      this.#pending = false;
      this.render();
    }
  }
}

customElements.define('approval-prompt', ApprovalPrompt);

export default ApprovalPrompt;
