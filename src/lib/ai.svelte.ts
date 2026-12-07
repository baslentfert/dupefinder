/**
 * State for photo search: models, the index, the query and its results.
 *
 * Kept apart from the scan store because it has its own lifecycle — models
 * are downloaded once, indexing is incremental, and a search is a question
 * asked repeatedly against whatever the index holds — and none of it depends
 * on a scan having run.
 */

import * as api from './api';
import { store } from './store.svelte';
import type {
	AiFeature,
	AiStatus,
	DownloadEvent,
	IndexEvent,
	IndexSummary,
	Person,
	SearchHit
} from './types';

export type AgeBand = { id: string; label: string; min?: number; max?: number };

/** Face-based age is an estimate, so the filters are bands rather than years. */
export const ageBands: AgeBand[] = [
	{ id: 'baby', label: 'Baby (0–2)', min: 0, max: 2 },
	{ id: 'child', label: 'Child (3–12)', min: 3, max: 12 },
	{ id: 'teen', label: 'Teen (13–19)', min: 13, max: 19 },
	{ id: 'adult', label: 'Adult (20–59)', min: 20, max: 59 },
	{ id: 'senior', label: 'Senior (60+)', min: 60 }
];

const PAGE = 120;

class AiStore {
	status = $state<AiStatus | null>(null);
	download = $state<DownloadEvent | null>(null);
	downloadError = $state<string | null>(null);

	indexing = $state<IndexEvent | null>(null);
	lastIndex = $state<IndexSummary | null>(null);
	indexSearch = $state(true);
	indexFaces = $state(true);
	useGpu = $state(true);
	/** Whether the last run really used the GPU, as opposed to being allowed to. */
	gpuActive = $state<boolean | null>(null);

	query = $state('');
	band = $state<string | null>(null);
	faceCount = $state<'any' | 'none' | 'one' | 'many'>('any');
	person = $state<Person | null>(null);

	hits = $state<SearchHit[]>([]);
	total = $state(0);
	searching = $state(false);
	searched = $state(false);
	error = $state<string | null>(null);

	people = $state<Person[]>([]);
	loadingPeople = $state(false);
	peopleLoaded = $state(false);

	installed(feature: AiFeature): boolean {
		return this.status?.features.find((f) => f.feature === feature)?.installed ?? false;
	}

	feature(feature: AiFeature) {
		return this.status?.features.find((f) => f.feature === feature);
	}

	async refresh() {
		try {
			this.status = await api.aiStatus();
		} catch (e) {
			this.error = String(e);
		}
	}

	/** Wire up the engine events. Returns the teardown. */
	listen() {
		return api.subscribeAi({
			onDownload: (event) => (this.download = event),
			onDownloadFinished: ({ error }) => {
				this.download = null;
				this.downloadError = error;
				void this.refresh();
			},
			onIndex: (event) => {
				this.indexing = event;
				if (event.kind === 'finished') this.lastIndex = event.summary;
			},
			onGpu: (active) => (this.gpuActive = active),
			onIndexFinished: () => {
				this.indexing = null;
				store.activity = 'idle';
				this.peopleLoaded = false;
				void this.refresh();
			}
		});
	}

	async downloadFeature(feature: AiFeature) {
		this.downloadError = null;
		try {
			await api.aiDownload(feature);
			this.download = { feature, file: '', done: 0, total: this.feature(feature)?.totalBytes ?? 0 };
		} catch (e) {
			this.downloadError = String(e);
		}
	}

	async removeFeature(feature: AiFeature) {
		try {
			await api.aiRemoveModels(feature);
			await this.refresh();
		} catch (e) {
			this.error = String(e);
		}
	}

	async clearIndex() {
		try {
			await api.aiClearIndex();
			this.hits = [];
			this.total = 0;
			this.people = [];
			this.peopleLoaded = false;
			await this.refresh();
		} catch (e) {
			this.error = String(e);
		}
	}

	async startIndex() {
		const roots = store.scanConfig.roots.map(String);
		this.error = null;
		try {
			await api.aiStartIndex({
				roots,
				search: this.indexSearch && this.installed('search'),
				faces: this.indexFaces && this.installed('faces'),
				gpu: this.useGpu
			});
			store.activity = 'indexing';
			this.indexing = { kind: 'enumerating', files: 0 };
		} catch (e) {
			this.error = String(e);
		}
	}

	private request(offset: number) {
		const band = ageBands.find((b) => b.id === this.band);
		return {
			query: this.query.trim() || undefined,
			minAge: band?.min,
			maxAge: band?.max,
			minFaces: this.faceCount === 'one' ? 1 : this.faceCount === 'many' ? 2 : undefined,
			maxFaces: this.faceCount === 'none' ? 0 : this.faceCount === 'one' ? 1 : undefined,
			person: this.person?.id,
			offset,
			limit: PAGE
		};
	}

	async search() {
		this.searching = true;
		this.error = null;
		try {
			const page = await api.aiSearch(this.request(0));
			this.hits = page.hits;
			this.total = page.total;
			this.searched = true;
		} catch (e) {
			this.error = String(e);
		} finally {
			this.searching = false;
		}
	}

	async loadMore() {
		if (this.searching || this.hits.length >= this.total) return;
		this.searching = true;
		try {
			const page = await api.aiSearch(this.request(this.hits.length));
			this.hits = [...this.hits, ...page.hits];
		} catch (e) {
			this.error = String(e);
		} finally {
			this.searching = false;
		}
	}

	async loadPeople() {
		this.loadingPeople = true;
		try {
			this.people = await api.aiPeople(3);
			this.peopleLoaded = true;
		} catch (e) {
			this.error = String(e);
		} finally {
			this.loadingPeople = false;
		}
	}

	pickPerson(person: Person | null) {
		this.person = person;
		void this.search();
	}
}

export const ai = new AiStore();
