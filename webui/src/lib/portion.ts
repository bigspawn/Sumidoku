import { useCallback, useState } from 'react';
import { useLocation } from 'react-router-dom';

export const PORTION_STEP = 50;

export interface PortionEntry {
	resetKey: string;
	limit: number;
}

// Remembered per history entry and list name, so going back from a chapter restores the drawn rows
const portionMemory = new Map<string, PortionEntry>();

function portionKey(locationKey: string, name: string): string {
	return `${locationKey}\u0000${name}`;
}

export interface PortionRows<T> {
	rows: T[];
	more: boolean;
}

export function portionRows<T>(rows: readonly T[], limit: number): PortionRows<T> {
	return { rows: rows.slice(0, limit), more: rows.length > limit };
}

export function portionLimit(
	memory: ReadonlyMap<string, PortionEntry>,
	locationKey: string,
	name: string,
	resetKey: string
): number {
	const saved = memory.get(portionKey(locationKey, name));
	return saved && saved.resetKey === resetKey ? saved.limit : PORTION_STEP;
}

export function rememberPortion(
	memory: Map<string, PortionEntry>,
	locationKey: string,
	name: string,
	resetKey: string,
	limit: number
): void {
	memory.set(portionKey(locationKey, name), { resetKey, limit });
}

export function growPortion(
	memory: Map<string, PortionEntry>,
	locationKey: string,
	name: string,
	resetKey: string
): number {
	const limit = portionLimit(memory, locationKey, name, resetKey) + PORTION_STEP;
	rememberPortion(memory, locationKey, name, resetKey, limit);
	return limit;
}

interface PortionSnapshot extends PortionEntry {
	locationKey: string;
	name: string;
}

function snapshotFor(locationKey: string, name: string, resetKey: string): PortionSnapshot {
	const limit = portionLimit(portionMemory, locationKey, name, resetKey);
	rememberPortion(portionMemory, locationKey, name, resetKey, limit);
	return { locationKey, name, resetKey, limit };
}

export function usePortion(name: string, resetKey: string): { limit: number; more: () => void } {
	const { key: locationKey } = useLocation();
	const [state, setState] = useState<PortionSnapshot>(() => snapshotFor(locationKey, name, resetKey));
	let current = state;
	if (state.locationKey !== locationKey || state.name !== name || state.resetKey !== resetKey) {
		// A reset changes the limit in the same render instead of showing the old rows for a paint
		current = snapshotFor(locationKey, name, resetKey);
		setState(current);
	}
	const more = useCallback(() => {
		setState(() => {
			const limit = growPortion(portionMemory, locationKey, name, resetKey);
			return { locationKey, name, resetKey, limit };
		});
	}, [locationKey, name, resetKey]);
	return { limit: current.limit, more };
}
