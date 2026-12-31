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
 * <approval-prompt> — asks the user to approve or deny each tool call the
 * server paused on. Posts the per-call decisions to the session's approval
 * endpoint.
 *
 * @attr {string} approval-id - id from the stream's `approval_request` event
 * @attr {string} session-id - chat session id
 * @attr {string} reason - why the calls need approval
 * @attr {string} tool-calls - JSON array of pending tool calls
 * @attr {string} resolved - "approved" | "denied" | "mixed" | "expired" once settled
 */
class ApprovalPrompt extends HTMLElement {
  static observedAttributes = [
    'approval-id',
    'session-id',
    'reason',
    'tool-calls',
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

    const reason = escapeHtml(this.getAttribute('reason') || '');
    const buttonBase =
      'inline-flex items-center justify-center rounded-[12px] px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed';
    const selectedRing = 'ring-2 ring-ink ring-offset-2 ring-offset-mist';
    const disabled = this.#pending ? 'disabled' : '';
    const calls = this.toolCalls
      .map((call) => {
        const id = call.id || '';
        const decision = this.#decisions.get(id);
        const approveSelected = decision === true;
        const denySelected = decision === false;
        return `
          <li class="rounded-lg border border-line bg-mist p-2" data-tool-call-id="${escapeHtml(id)}">
            <div class="text-sm font-semibold text-ink">${escapeHtml(call.function?.name || '')}</div>
            <pre class="mt-1 overflow-auto whitespace-pre-wrap break-all text-xs text-muted">${escapeHtml(call.function?.arguments || '')}</pre>
            <div class="mt-2 flex gap-2">
              <button data-decision="approve" data-call-id="${escapeHtml(id)}" type="button" aria-pressed="${approveSelected}" class="${buttonBase} bg-teal-strong text-white hover:bg-teal ${approveSelected ? selectedRing : ''}" ${disabled}>Approve</button>
              <button data-decision="deny" data-call-id="${escapeHtml(id)}" type="button" aria-pressed="${denySelected}" class="${buttonBase} bg-mist text-ink hover:bg-line ${denySelected ? selectedRing : ''}" ${disabled}>Deny</button>
            </div>
          </li>`;
      })
      .join('');

    const submitDisabled = this.#pending || !this.allDecided();
    this.innerHTML = `
      <div class="mb-4 flex justify-start">
        <div class="w-full rounded-bubble border border-amber-ink bg-card p-4 text-body md:p-6">
          <div class="text-sm font-bold text-amber-ink">Approval required</div>
          <p class="mt-1 text-sm text-body">${reason}</p>
          <ul class="mt-3 space-y-2">${calls}</ul>
          <div class="mt-4 flex items-center gap-3">
            <button data-submit type="button" class="inline-flex items-center justify-center rounded-[12px] bg-teal-strong px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-teal disabled:cursor-not-allowed disabled:opacity-50" ${submitDisabled ? 'disabled' : ''}>Submit decisions</button>
            <span class="text-xs text-muted">Choose Approve or Deny for each tool call.</span>
          </div>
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
        if (this.toolCalls.length === 1) {
          this.submit();
        } else {
          this.render();
        }
      });
    }
    this.querySelector('[data-submit]')?.addEventListener('click', () =>
      this.submit(),
    );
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
