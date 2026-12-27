// Minimal DOM for client-render tests: React 19 only needs element nodes, attributes, events and a document root here.

interface Listener {
	(event: FakeEvent): void;
}

class FakeEvent {
	type: string;
	bubbles = false;
	defaultPrevented = false;
	target: unknown = null;
	currentTarget: unknown = null;
	_stopped = false;

	constructor(type: string, init: Record<string, unknown> = {}) {
		this.type = type;
		Object.assign(this, init);
	}

	preventDefault() {
		this.defaultPrevented = true;
	}

	stopPropagation() {
		this._stopped = true;
	}
}

class FakeNode {
	nodeType: number;
	nodeName: string;
	ownerDocument: FakeDocument | null;
	parentNode: FakeNode | null = null;
	childNodes: FakeNode[] = [];
	_listeners = new Map<string, Listener[]>();

	constructor(nodeType: number, nodeName: string, ownerDocument: FakeDocument | null) {
		this.nodeType = nodeType;
		this.nodeName = nodeName;
		this.ownerDocument = ownerDocument;
	}

	get firstChild() {
		return this.childNodes[0] ?? null;
	}

	get lastChild() {
		return this.childNodes[this.childNodes.length - 1] ?? null;
	}

	get nextSibling() {
		if (!this.parentNode) return null;
		const index = this.parentNode.childNodes.indexOf(this);
		return this.parentNode.childNodes[index + 1] ?? null;
	}

	get previousSibling() {
		if (!this.parentNode) return null;
		const index = this.parentNode.childNodes.indexOf(this);
		return index > 0 ? this.parentNode.childNodes[index - 1] : null;
	}

	appendChild(child: FakeNode) {
		if (child.parentNode) child.parentNode.removeChild(child);
		child.parentNode = this;
		this.childNodes.push(child);
		return child;
	}

	insertBefore(child: FakeNode, reference: FakeNode | null) {
		if (child.parentNode) child.parentNode.removeChild(child);
		if (!reference) return this.appendChild(child);
		const index = this.childNodes.indexOf(reference);
		if (index < 0) return this.appendChild(child);
		child.parentNode = this;
		this.childNodes.splice(index, 0, child);
		return child;
	}

	removeChild(child: FakeNode) {
		const index = this.childNodes.indexOf(child);
		if (index >= 0) this.childNodes.splice(index, 1);
		child.parentNode = null;
		return child;
	}

	replaceChild(newChild: FakeNode, oldChild: FakeNode) {
		if (newChild.parentNode) newChild.parentNode.removeChild(newChild);
		const index = this.childNodes.indexOf(oldChild);
		if (index >= 0) {
			this.childNodes[index] = newChild;
			newChild.parentNode = this;
			oldChild.parentNode = null;
		}
		return oldChild;
	}

	contains(node: FakeNode | null) {
		let current: FakeNode | null = node;
		while (current) {
			if (current === this) return true;
			current = current.parentNode;
		}
		return false;
	}

	addEventListener(type: string, listener: Listener) {
		const listeners = this._listeners.get(type) ?? [];
		listeners.push(listener);
		this._listeners.set(type, listeners);
	}

	removeEventListener(type: string, listener: Listener) {
		const listeners = this._listeners.get(type);
		if (!listeners) return;
		const index = listeners.indexOf(listener);
		if (index >= 0) listeners.splice(index, 1);
	}

	dispatchEvent(event: FakeEvent) {
		event.target = event.target ?? this;
		let current: FakeNode | null = this;
		while (current) {
			event.currentTarget = current;
			const listeners = current._listeners.get(event.type);
			if (listeners) {
				for (const listener of [...listeners]) listener.call(current, event);
			}
			if (event._stopped) break;
			current = current.parentNode;
		}
		return !event.defaultPrevented;
	}
}

class FakeElement extends FakeNode {
	tagName: string;
	localName: string;
	namespaceURI = 'http://www.w3.org/1999/xhtml';
	_attrs = new Map<string, string>();
	_value = '';
	_checked = false;
	selectionStart = 0;
	selectionEnd = 0;
	style: Record<string, unknown> & { setProperty: (key: string, value: string) => void; removeProperty: (key: string) => void; cssText: string };
	classList: {
		add: (...names: string[]) => void;
		remove: (...names: string[]) => void;
		toggle: (name: string, force?: boolean) => void;
		contains: (name: string) => boolean;
	};

	constructor(tag: string, document: FakeDocument) {
		super(1, tag.toUpperCase(), document);
		this.tagName = tag.toUpperCase();
		this.localName = tag.toLowerCase();
		this.style = {
			cssText: '',
			setProperty(key: string, value: string) {
				this[key] = value;
			},
			removeProperty(key: string) {
				delete this[key];
			}
		};
		const element = this;
		this.classList = {
			add(...names: string[]) {
				const classes = new Set(element.className.split(/\s+/).filter(Boolean));
				for (const name of names) classes.add(name);
				element.className = [...classes].join(' ');
			},
			remove(...names: string[]) {
				const classes = new Set(element.className.split(/\s+/).filter(Boolean));
				for (const name of names) classes.delete(name);
				element.className = [...classes].join(' ');
			},
			toggle(name: string, force?: boolean) {
				const has = this.contains(name);
				const next = force ?? !has;
				if (next) this.add(name);
				else this.remove(name);
				return next;
			},
			contains(name: string) {
				return element.className.split(/\s+/).includes(name);
			}
		};
	}

	get className() {
		return this._attrs.get('class') ?? '';
	}

	set className(value: string) {
		this._attrs.set('class', String(value));
	}

	get id() {
		return this._attrs.get('id') ?? '';
	}

	set id(value: string) {
		this._attrs.set('id', String(value));
	}

	get hidden() {
		return this._attrs.has('hidden');
	}

	set hidden(value: boolean) {
		if (value) this._attrs.set('hidden', '');
		else this._attrs.delete('hidden');
	}

	get value() {
		return this._value;
	}

	set value(value: string) {
		this._value = value == null ? '' : String(value);
	}

	get checked() {
		return this._checked;
	}

	set checked(value: boolean) {
		this._checked = Boolean(value);
	}

	get type() {
		return this._attrs.get('type') ?? (this.localName === 'input' ? 'text' : '');
	}

	set type(value: string) {
		this._attrs.set('type', String(value));
	}

	get disabled() {
		return this._attrs.has('disabled');
	}

	set disabled(value: boolean) {
		if (value) this._attrs.set('disabled', '');
		else this._attrs.delete('disabled');
	}

	get textContent() {
		return this.childNodes.map((child) => child.textContent ?? '').join('');
	}

	set textContent(value: string) {
		this.childNodes = [];
		if (value !== '' && value != null) this.appendChild(new FakeText(String(value), this.ownerDocument!));
	}

	get innerHTML() {
		return this.textContent;
	}

	set innerHTML(value: string) {
		this.childNodes = [];
		if (value) this.appendChild(new FakeText(String(value), this.ownerDocument!));
	}

	setAttribute(name: string, value: string) {
		this._attrs.set(name, String(value));
		if (name.startsWith('on')) this[name] = () => {};
	}

	getAttribute(name: string) {
		return this._attrs.has(name) ? this._attrs.get(name)! : null;
	}

	hasAttribute(name: string) {
		return this._attrs.has(name);
	}

	removeAttribute(name: string) {
		this._attrs.delete(name);
	}

	setAttributeNS(_namespace: string, name: string, value: string) {
		this.setAttribute(name, value);
	}

	getBoundingClientRect() {
		return { top: 0, left: 0, width: 0, height: 0, bottom: 0, right: 0 };
	}

	focus() {
		if (this.ownerDocument) this.ownerDocument.activeElement = this;
	}

	blur() {
		if (this.ownerDocument && this.ownerDocument.activeElement === this) {
			this.ownerDocument.activeElement = this.ownerDocument.body;
		}
	}

	scrollIntoView() {}

	remove() {
		this.parentNode?.removeChild(this);
	}

	querySelector(selector: string) {
		return this.querySelectorAll(selector)[0] ?? null;
	}

	querySelectorAll(selector: string) {
		const matches: FakeElement[] = [];
		const walk = (node: FakeNode) => {
			for (const child of node.childNodes) {
				if (child.nodeType === 1) {
					const element = child as FakeElement;
					if (matchesSelector(element, selector)) matches.push(element);
					walk(element);
				}
			}
		};
		walk(this);
		return matches;
	}
}

class FakeText extends FakeNode {
	nodeValue: string;
	data: string;

	constructor(data: string, document: FakeDocument) {
		super(3, '#text', document);
		this.nodeValue = data;
		this.data = data;
	}

	get textContent() {
		return this.nodeValue;
	}

	set textContent(value: string) {
		this.nodeValue = value;
		this.data = value;
	}
}

function matchesSelector(element: FakeElement, selector: string): boolean {
	for (const candidate of selector.split(',')) {
		let pattern = candidate.trim();
		if (!pattern) continue;
		let matched = true;
		const tag = pattern.match(/^[a-zA-Z][\w-]*/);
		if (tag) {
			matched = matched && element.localName === tag[0].toLowerCase();
			pattern = pattern.slice(tag[0].length);
		}
		while (pattern.length > 0 && matched) {
			if (pattern.startsWith('#')) {
				const id = pattern.slice(1).match(/^[\w-]+/)?.[0] ?? '';
				matched = element.id === id;
				pattern = pattern.slice(1 + id.length);
			} else if (pattern.startsWith('.')) {
				const cls = pattern.slice(1).match(/^[\w-]+/)?.[0] ?? '';
				matched = element.classList.contains(cls);
				pattern = pattern.slice(1 + cls.length);
			} else if (pattern.startsWith('[')) {
				const end = pattern.indexOf(']');
				const body = pattern.slice(1, end);
				const equals = body.indexOf('=');
				if (equals < 0) {
					matched = element.hasAttribute(body);
				} else {
					const name = body.slice(0, equals);
					let value = body.slice(equals + 1);
					if ((value.startsWith('"') && value.endsWith('"')) || (value.startsWith("'") && value.endsWith("'"))) {
						value = value.slice(1, -1);
					}
					matched = element.getAttribute(name) === value;
				}
				pattern = pattern.slice(end + 1);
			} else {
				matched = false;
			}
		}
		if (matched) return true;
	}
	return false;
}

class FakeDocument extends FakeNode {
	documentElement: FakeElement;
	body: FakeElement;
	activeElement: FakeElement;
	defaultView: unknown;

	constructor() {
		super(9, '#document', null);
		this.ownerDocument = this;
		this.documentElement = new FakeElement('html', this);
		this.body = new FakeElement('body', this);
		this.documentElement.appendChild(this.body);
		this.appendChild(this.documentElement);
		this.activeElement = this.body;
		this.implementation = { createHTMLDocument: () => new FakeDocument() };
	}

	createElement(tag: string) {
		return new FakeElement(tag, this);
	}

	createElementNS(namespace: string, tag: string) {
		const element = new FakeElement(tag, this);
		element.namespaceURI = namespace;
		return element;
	}

	createTextNode(text: string) {
		return new FakeText(text, this);
	}

	createComment(text: string) {
		const node = new FakeNode(8, '#comment', this);
		node.nodeValue = text;
		return node;
	}

	getElementById(id: string): FakeElement | null {
		return this.querySelector(`#${id}`);
	}

	querySelector(selector: string): FakeElement | null {
		return this.querySelectorAll(selector)[0] ?? null;
	}

	querySelectorAll(selector: string): FakeElement[] {
		const matches: FakeElement[] = [];
		const walk = (node: FakeNode) => {
			for (const child of node.childNodes) {
				if (child.nodeType === 1) {
					const element = child as FakeElement;
					if (matchesSelector(element, selector)) matches.push(element);
					walk(element);
				}
			}
		};
		walk(this);
		return matches;
	}
}

export function installFakeDom() {
	const document = new FakeDocument();
	const listeners = new Map<string, Listener[]>();
	const storage = new Map<string, string>();
	const localStorage = {
		getItem: (key: string) => storage.get(key) ?? null,
		setItem: (key: string, value: string) => {
			storage.set(key, String(value));
		},
		removeItem: (key: string) => {
			storage.delete(key);
		},
		clear: () => storage.clear()
	};
	const location = {
		pathname: '/',
		search: '',
		href: 'http://localhost/',
		origin: 'http://localhost',
		assign: (_url: string) => {}
	};
	const window: Record<string, unknown> = {
		document,
		navigator: { language: 'en-US', userAgent: 'node' },
		localStorage,
		sessionStorage: localStorage,
		location,
		innerWidth: 1024,
		innerHeight: 768,
		getComputedStyle: () => ({ getPropertyValue: () => '' }),
		matchMedia: () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} }),
		requestAnimationFrame: (callback: (time: number) => void) => setTimeout(() => callback(Date.now()), 0),
		cancelAnimationFrame: (id: number) => clearTimeout(id),
		setTimeout,
		clearTimeout,
		setInterval,
		clearInterval,
		MessageChannel: globalThis.MessageChannel,
		addEventListener: (type: string, listener: Listener) => {
			const list = listeners.get(type) ?? [];
			list.push(listener);
			listeners.set(type, list);
		},
		removeEventListener: (type: string, listener: Listener) => {
			const list = listeners.get(type);
			if (!list) return;
			const index = list.indexOf(listener);
			if (index >= 0) list.splice(index, 1);
		}
	};
	window.window = window;
	document.defaultView = window;

	const classes: Record<string, unknown> = {
		HTMLElement: FakeElement,
		HTMLDivElement: FakeElement,
		HTMLSpanElement: FakeElement,
		HTMLIFrameElement: class extends FakeElement {},
		HTMLInputElement: class extends FakeElement {},
		HTMLTextAreaElement: class extends FakeElement {},
		HTMLSelectElement: class extends FakeElement {},
		HTMLButtonElement: class extends FakeElement {},
		HTMLAnchorElement: class extends FakeElement {},
		SVGElement: class extends FakeElement {},
		Node: FakeNode,
		Element: FakeElement,
		Event: FakeEvent,
		MouseEvent: FakeEvent,
		KeyboardEvent: FakeEvent,
		CustomEvent: FakeEvent,
		DOMException
	};
	for (const [name, value] of Object.entries(classes)) {
		globalThis[name] = value;
		window[name] = value;
	}

	globalThis.document = document;
	globalThis.window = window;
	Object.defineProperty(globalThis, 'navigator', { configurable: true, value: window.navigator });
	Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: localStorage });
	Object.defineProperty(globalThis, 'location', { configurable: true, value: location });
	document.oninput = () => {};

	return { document, window, localStorage };
}
