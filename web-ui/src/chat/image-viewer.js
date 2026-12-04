/**
 * <hq-image-viewer> — full-screen lightbox for markdown images.
 *
 * Page-specific to the chat page. The element stays hidden until open() is
 * called. A single instance is shared by every message bubble through
 * openImage(), so a conversation only ever has one overlay.
 *
 * @method open(src, alt) - show an image in the overlay
 * @method close() - hide the overlay
 *
 * Light DOM: a fixed overlay with a close button and the image. Clicking the
 * backdrop, the close button, or pressing Escape dismisses it.
 */

const CLOSE_SVG =
  '<svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg>';

class HqImageViewer extends HTMLElement {
  #initialized = false;
  #backdrop = null;
  #image = null;
  #closeButton = null;
  #lastFocus = null;
  #onKeydown = null;

  connectedCallback() {
    if (this.#initialized) return;
    this.#initialized = true;

    this.innerHTML = `
      <div data-hq-backdrop role="dialog" aria-modal="true" aria-label="Image preview" class="fixed inset-0 z-[10000] flex items-center justify-center bg-black/85 p-4 sm:p-8" style="display:none">
        <button type="button" data-hq-close aria-label="Close image" class="absolute right-4 top-4 flex size-9 items-center justify-center rounded-full bg-black/50 text-white hover:bg-black/70 focus:outline-none focus:ring-2 focus:ring-white/70">${CLOSE_SVG}</button>
        <img data-hq-image class="max-h-full max-w-full rounded-lg object-contain shadow-2xl" alt="">
      </div>
    `;

    this.#backdrop = this.querySelector('[data-hq-backdrop]');
    this.#image = this.querySelector('[data-hq-image]');
    this.#closeButton = this.querySelector('[data-hq-close]');

    this.#backdrop.addEventListener('click', (e) => {
      if (e.target === this.#backdrop) this.close();
    });
    this.#closeButton.addEventListener('click', () => this.close());
  }

  open(src, alt = '') {
    if (!this.#initialized) this.connectedCallback();

    if (this.#backdrop.style.display === 'none') {
      this.#lastFocus = document.activeElement;
    }
    this.#image.src = src;
    this.#image.alt = alt;
    this.#backdrop.style.display = '';

    if (this.#onKeydown) {
      document.removeEventListener('keydown', this.#onKeydown);
    }
    this.#onKeydown = (e) => {
      if (e.key === 'Escape') this.close();
    };
    document.addEventListener('keydown', this.#onKeydown);

    this.#closeButton.focus();
  }

  close() {
    if (!this.#initialized || this.#backdrop.style.display === 'none') return;

    this.#backdrop.style.display = 'none';
    this.#image.removeAttribute('src');

    if (this.#onKeydown) {
      document.removeEventListener('keydown', this.#onKeydown);
      this.#onKeydown = null;
    }

    this.#lastFocus?.focus?.();
    this.#lastFocus = null;
    this.dispatchEvent(new CustomEvent('close', { bubbles: true }));
  }
}

customElements.define('hq-image-viewer', HqImageViewer);

let sharedViewer = null;

/**
 * Show `src` in the shared lightbox, creating it on first use.
 */
export function openImage(src, alt = '') {
  if (!sharedViewer) {
    sharedViewer = document.createElement('hq-image-viewer');
    document.body.appendChild(sharedViewer);
  }
  sharedViewer.open(src, alt);
}
