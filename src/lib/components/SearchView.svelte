<script lang="ts">
	import { onMount } from 'svelte';

	import * as api from '$lib/api';
	import { ai, ageBands } from '$lib/ai.svelte';
	import { bytes, count, date, duration, fileName } from '$lib/format';
	import { autoLoad } from '$lib/scroll';
	import { store } from '$lib/store.svelte';
	import type { AiFeature } from '$lib/types';
	import FaceCrop from './FaceCrop.svelte';

	onMount(() => {
		void ai.refresh();
	});

	const features: { id: AiFeature; title: string; blurb: string }[] = [
		{
			id: 'search',
			title: 'Search by description',
			blurb:
				'Find photos by what is in them — “kinderen op het strand”, “birthday cake”, “skiing”. Works in Dutch and English. Runs on this PC; nothing is uploaded.'
		},
		{
			id: 'faces',
			title: 'Faces and ages',
			blurb:
				'Finds faces, estimates a rough age for each, and groups photos of the same person. Age is an estimate and is often several years off.'
		}
	];

	const ready = $derived(ai.installed('search') || ai.installed('faces'));
	const busy = $derived(store.activity !== 'idle');
	const stats = $derived(ai.status?.stats);

	function percent(done: number, total: number): number {
		return total > 0 ? Math.min(100, (done / total) * 100) : 0;
	}

	function onSubmit(event: SubmitEvent) {
		event.preventDefault();
		void ai.search();
	}

	function pickBand(id: string) {
		ai.band = ai.band === id ? null : id;
		void ai.search();
	}

	const hasFilter = $derived(
		ai.query.trim() !== '' || ai.band !== null || ai.faceCount !== 'any' || ai.person !== null
	);
</script>

<div class="view">
	<section class="card">
		<header>
			<h2>Photo search</h2>
			{#if stats && stats.photos > 0}
				<span class="muted">
					{count(stats.photos)} photos indexed · {count(stats.faces)} faces
				</span>
			{/if}
		</header>

		<div class="features">
			{#each features as f (f.id)}
				{@const status = ai.feature(f.id)}
				<div class="feature">
					<div class="text">
						<strong>{f.title}</strong>
						<p>{f.blurb}</p>
					</div>

					<div class="action">
						{#if !status}
							<span class="muted">…</span>
						{:else if status.installed}
							<span class="ok">Installed</span>
							<button class="link" onclick={() => ai.removeFeature(f.id)}>Remove</button>
						{:else if ai.download && ai.download.feature === f.id}
							<div class="bar"><span style:width="{percent(ai.download.done, ai.download.total)}%"></span></div>
							<span class="muted">
								{bytes(ai.download.done)} of {bytes(ai.download.total)}
							</span>
							<button class="link" onclick={() => api.aiCancelDownload()}>Cancel</button>
						{:else}
							<button
								class="primary"
								disabled={ai.status?.downloading}
								onclick={() => ai.downloadFeature(f.id)}
							>
								Download {bytes(status.missingBytes)}
							</button>
						{/if}
					</div>
				</div>
			{/each}
		</div>

		{#if ai.downloadError}
			<p class="problem">{ai.downloadError}</p>
		{/if}
	</section>

	{#if ready}
		<section class="card">
			<header>
				<h2>Index</h2>
			</header>

			{#if ai.indexing}
				<div class="progress">
					{#if ai.indexing.kind === 'enumerating'}
						<span>Looking for photos… {count(ai.indexing.files)} found</span>
					{:else if ai.indexing.kind === 'analysing'}
						<div class="bar">
							<span style:width="{percent(ai.indexing.done, ai.indexing.total)}%"></span>
						</div>
						<span class="muted">
							{count(ai.indexing.done)} of {count(ai.indexing.total)} photos · {count(ai.indexing.faces)}
							faces found
						</span>
						<span class="path" title={ai.indexing.path}>{fileName(ai.indexing.path)}</span>
					{/if}
					<button onclick={() => api.cancelScan()}>Stop</button>
				</div>
			{:else}
				<p class="muted">
					{#if store.scanConfig.roots.length === 0}
						Choose folders under <strong>Setup</strong> first; the same folders are used here.
					{:else}
						Reads the {store.scanConfig.roots.length} folder{store.scanConfig.roots.length === 1
							? ''
							: 's'} chosen under Setup. Photos that were already analysed are skipped, so running
						it again only does new work.
					{/if}
				</p>

				<div class="row">
					<label class:off={!ai.installed('search')}>
						<input
							type="checkbox"
							bind:checked={ai.indexSearch}
							disabled={!ai.installed('search')}
						/>
						Descriptions
					</label>
					<label class:off={!ai.installed('faces')}>
						<input type="checkbox" bind:checked={ai.indexFaces} disabled={!ai.installed('faces')} />
						Faces and ages
					</label>

					<label title="Runs the models on the graphics card through DirectML. Falls back to the CPU if there is none.">
						<input type="checkbox" bind:checked={ai.useGpu} />
						Use GPU
					</label>

					<span class="grow"></span>

					{#if stats && stats.photos > 0}
						<button class="link" disabled={busy} onclick={() => ai.clearIndex()}>
							Clear index
						</button>
					{/if}
					<button
						class="primary"
						disabled={busy ||
							store.scanConfig.roots.length === 0 ||
							(!(ai.indexSearch && ai.installed('search')) &&
								!(ai.indexFaces && ai.installed('faces')))}
						onclick={() => ai.startIndex()}
					>
						Index photos
					</button>
				</div>

				{#if ai.lastIndex}
					<p class="muted small">
						Last run: {count(ai.lastIndex.analysed)} analysed, {count(ai.lastIndex.alreadyKnown)}
						already known, {count(ai.lastIndex.facesFound)} faces, in {duration(ai.lastIndex.elapsedMs)}.
						{#if ai.gpuActive !== null}{ai.gpuActive ? 'Ran on the GPU.' : 'Ran on the CPU.'}{/if}
						{#if ai.lastIndex.failed > 0}{count(ai.lastIndex.failed)} could not be read.{/if}
					</p>
				{/if}
			{/if}
		</section>

		<section class="card">
			<form class="searchbar" onsubmit={onSubmit}>
				<input
					type="search"
					placeholder={ai.installed('search')
						? 'Describe what you are looking for…  e.g. “kind op de fiets”'
						: 'Download the search model to search by description'}
					bind:value={ai.query}
					disabled={!ai.installed('search')}
				/>
				<button class="primary" type="submit" disabled={ai.searching}>Search</button>
			</form>

			{#if ai.installed('faces')}
				<div class="filters">
					<span class="label">Age</span>
					{#each ageBands as band (band.id)}
						<button class="chip" class:on={ai.band === band.id} onclick={() => pickBand(band.id)}>
							{band.label}
						</button>
					{/each}

					<span class="label gap">People</span>
					<select
						bind:value={ai.faceCount}
						onchange={() => ai.search()}
						aria-label="Number of people in the photo"
					>
						<option value="any">Any</option>
						<option value="none">No people</option>
						<option value="one">One person</option>
						<option value="many">Two or more</option>
					</select>
				</div>

				<div class="people">
					<div class="people-head">
						<span class="label">Who</span>
						{#if ai.person}
							<button class="chip on" onclick={() => ai.pickPerson(null)}>
								<FaceCrop path={ai.person.path} bbox={ai.person.bbox} size={22} />
								{ai.person.photos} photos · clear
							</button>
						{/if}
						<button class="link" disabled={ai.loadingPeople} onclick={() => ai.loadPeople()}>
							{ai.loadingPeople
								? 'Finding people…'
								: ai.peopleLoaded
									? 'Refresh people'
									: 'Find people in my photos'}
						</button>
					</div>

					{#if ai.peopleLoaded}
						{#if ai.people.length === 0}
							<p class="muted small">
								Nobody appears in three or more photos yet. Index more photos with faces turned on.
							</p>
						{:else}
							<div class="faces">
								{#each ai.people as person (person.id)}
									<button
										class="face"
										class:picked={ai.person?.id === person.id}
										title="{person.photos} photos{person.typicalAge
											? ` · typically around ${person.typicalAge}`
											: ''}"
										onclick={() => ai.pickPerson(person)}
									>
										<FaceCrop path={person.path} bbox={person.bbox} size={64} />
										<span>{person.photos}</span>
									</button>
								{/each}
							</div>
						{/if}
					{/if}
				</div>
			{/if}
		</section>

		{#if ai.error}
			<p class="problem">{ai.error}</p>
		{/if}

		{#if ai.searching && ai.hits.length === 0}
			<p class="muted pad">Searching… the first search of a session loads the model and can take a few seconds.</p>
		{:else if ai.searched}
			<div class="results-head">
				<strong>{count(ai.total)}</strong> photo{ai.total === 1 ? '' : 's'}
				{#if ai.query.trim()}<span class="muted">best matches first</span>{/if}
			</div>

			{#if ai.hits.length === 0}
				<p class="muted pad">Nothing matched{hasFilter ? ' — try fewer filters' : ''}.</p>
			{:else}
				<div class="grid">
					{#each ai.hits as hit (hit.path)}
						<button
							class="tile"
							title={hit.path}
							ondblclick={() => api.revealInExplorer(hit.path)}
							onclick={() => api.revealInExplorer(hit.path)}
						>
							<img
								src={api.thumbnailUrl(hit.path, 256)}
								alt={fileName(hit.path)}
								loading="lazy"
								decoding="async"
							/>
							{#if hit.faces.some((f) => f.age > 0)}
								<span class="ages">
									{hit.faces
										.filter((f) => f.age > 0)
										.map((f) => f.age)
										.join(' · ')}
								</span>
							{/if}
							<span class="caption">
								{hit.takenAt ? date(hit.takenAt) : fileName(hit.path)}
							</span>
						</button>
					{/each}
				</div>

				{#if ai.hits.length < ai.total}
					<div class="more" use:autoLoad={() => ai.loadMore()}>
						<button onclick={() => ai.loadMore()}>
							Show more ({count(ai.total - ai.hits.length)} left)
						</button>
					</div>
				{/if}
			{/if}
		{:else}
			<p class="muted pad">
				Type a description, pick an age group, or choose a person to see matching photos.
			</p>
		{/if}
	{/if}
</div>

<style>
	.view {
		display: flex;
		flex-direction: column;
		gap: 14px;
		padding: 20px;
	}

	.card {
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 14px 16px;
		display: flex;
		flex-direction: column;
		gap: 12px;
	}

	header {
		display: flex;
		align-items: baseline;
		gap: 12px;
	}

	h2 {
		margin: 0;
		font-size: 15px;
	}

	.muted {
		color: var(--text-dim);
	}

	.small {
		font-size: 12px;
		margin: 0;
	}

	.pad {
		padding: 8px 4px;
	}

	.features {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}

	.feature {
		display: flex;
		gap: 16px;
		align-items: center;
		justify-content: space-between;
	}

	.feature p {
		margin: 2px 0 0;
		color: var(--text-dim);
		font-size: 12.5px;
		max-width: 62ch;
	}

	.action {
		display: flex;
		align-items: center;
		gap: 10px;
		flex: none;
	}

	.ok {
		color: var(--ok);
		font-weight: 500;
	}

	.link {
		background: none;
		border: none;
		color: var(--accent);
		padding: 2px 4px;
		cursor: pointer;
	}

	.link:disabled {
		color: var(--text-faint);
		cursor: default;
	}

	.problem {
		margin: 0;
		padding: 8px 12px;
		border-radius: 6px;
		background: var(--danger-soft);
		color: var(--danger);
	}

	.bar {
		width: 160px;
		height: 6px;
		border-radius: 3px;
		background: var(--surface-2);
		overflow: hidden;
	}

	.bar span {
		display: block;
		height: 100%;
		background: var(--accent);
		transition: width 0.15s;
	}

	.progress {
		display: flex;
		align-items: center;
		gap: 12px;
		flex-wrap: wrap;
	}

	.progress .bar {
		width: 240px;
	}

	.path {
		color: var(--text-faint);
		max-width: 260px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.row {
		display: flex;
		align-items: center;
		gap: 16px;
	}

	.row label {
		display: flex;
		gap: 6px;
		align-items: center;
	}

	.row label.off {
		color: var(--text-faint);
	}

	.grow {
		flex: 1;
	}

	.searchbar {
		display: flex;
		gap: 8px;
	}

	.searchbar input {
		flex: 1;
		padding: 8px 12px;
		font-size: 14px;
		border: 1px solid var(--border);
		border-radius: 6px;
		background: var(--bg);
		color: var(--text);
	}

	.filters,
	.people-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}

	.label {
		color: var(--text-dim);
		font-size: 12px;
		min-width: 40px;
	}

	.label.gap {
		margin-left: 14px;
	}

	.chip {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		padding: 4px 10px;
		border-radius: 999px;
		border: 1px solid var(--border);
		background: var(--surface);
		cursor: pointer;
	}

	.chip.on {
		background: var(--accent-soft);
		border-color: var(--accent);
		color: var(--accent);
	}

	select {
		padding: 4px 8px;
		border-radius: 6px;
		border: 1px solid var(--border);
		background: var(--surface);
		color: var(--text);
	}

	.people {
		display: flex;
		flex-direction: column;
		gap: 8px;
	}

	.faces {
		display: flex;
		flex-wrap: wrap;
		gap: 10px;
		max-height: 190px;
		overflow-y: auto;
		padding: 2px;
	}

	.face {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 2px;
		background: none;
		border: 2px solid transparent;
		border-radius: 10px;
		padding: 3px;
		cursor: pointer;
		color: var(--text-dim);
		font-size: 11px;
	}

	.face.picked {
		border-color: var(--accent);
	}

	.results-head {
		display: flex;
		gap: 10px;
		align-items: baseline;
		padding: 0 4px;
	}

	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(168px, 1fr));
		gap: 10px;
	}

	.tile {
		position: relative;
		padding: 0;
		border: 1px solid var(--border);
		border-radius: 8px;
		overflow: hidden;
		background: var(--photo-mat);
		aspect-ratio: 1;
		cursor: pointer;
	}

	.tile img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}

	.ages {
		position: absolute;
		top: 6px;
		right: 6px;
		padding: 1px 7px;
		border-radius: 999px;
		background: rgb(0 0 0 / 0.62);
		color: #fff;
		font-size: 11px;
	}

	.caption {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		padding: 14px 8px 5px;
		background: linear-gradient(transparent, rgb(0 0 0 / 0.6));
		color: #fff;
		font-size: 11px;
		text-align: left;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.more {
		display: flex;
		justify-content: center;
		padding: 12px;
	}
</style>
