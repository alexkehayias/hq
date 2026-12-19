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
 * <approval-prompt> — asks the user to approve tool calls the server paused
 * on. Posts the answer to the session's approval endpoint.
 *
 * @attr {string} approval-id - id from the stream's `approval_request` event
 * @attr {string} session-id - chat session id
 * @attr {string} reason - why the calls need approval
 * @attr {string} tool-calls - JSON array of pending tool calls
 * @attr {string} resolved - "approved" | "denied" | "expired" once settled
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

  render() {
    this.#initialized = true;

    const resolved = this.getAttribute('resolved');
    const reason = escapeHtml(this.getAttribute('reason') || '');
    const calls = this.toolCalls
      .map(
        (call) => `
          <li class="rounded-lg border border-line bg-card p-2">
            <div class="text-sm font-semibold text-ink">${escapeHtml(call.function?.name || '')}</div>
            <pre class="mt-1 overflow-auto whitespace-pre-wrap break-all text-xs text-muted">${escapeHtml(call.function?.arguments || '')}</pre>
          </li>`,
      )
      .join('');

    if (resolved) {
      const label =
        resolved === 'approved'
          ? 'Approved'
          : resolved === 'expired'
            ? 'Expired'
            : 'Denied';
      this.innerHTML = `
        <div class="mb-4 flex justify-start">
          <div class="rounded-full bg-mist px-3 py-1 text-xs font-medium text-muted">${label}: ${reason}</div>
        </div>
      `;
      return;
    }

    this.innerHTML = `
      <div class="mb-4 flex justify-start">
        <div class="w-full rounded-bubble border border-amber-ink bg-amber-tint p-4 text-body md:p-6">
          <div class="text-sm font-bold text-amber-ink">Approval required</div>
          <p class="mt-1 text-sm text-body">${reason}</p>
          <ul class="mt-3 space-y-2">${calls}</ul>
          <div class="mt-4 flex gap-2">
            <button data-approve type="button" class="inline-flex items-center justify-center rounded-[12px] bg-teal-strong px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-teal">Approve</button>
            <button data-deny type="button" class="inline-flex items-center justify-center rounded-[12px] bg-mist px-4 py-2 text-sm font-medium text-ink transition-colors hover:bg-line">Deny</button>
          </div>
        </div>
      </div>
    `;

    this.querySelector('[data-approve]').addEventListener('click', () =>
      this.answer(true),
    );
    this.querySelector('[data-deny]').addEventListener('click', () =>
      this.answer(false),
    );
  }

  async answer(approved) {
    if (this.#pending || this.hasAttribute('resolved')) return;
    this.#pending = true;

    const approvalId = this.getAttribute('approval-id');
    const sessionId = this.getAttribute('session-id');
    const buttons = this.querySelectorAll('button');
    for (const button of buttons) button.disabled = true;

    try {
      const response = await fetch(
        `/api/chat/${encodeURIComponent(sessionId)}/approval`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            approval_id: approvalId,
            approved,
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
      this.setAttribute('resolved', approved ? 'approved' : 'denied');
    } catch (error) {
      console.error('Failed to answer approval:', error);
      this.#pending = false;
      for (const button of buttons) button.disabled = false;
    }
  }
}

customElements.define('approval-prompt', ApprovalPrompt);

export default ApprovalPrompt;
