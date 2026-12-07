<script lang="ts">
	/**
	 * A square close-up of one face, cut out of the photo it was found in.
	 *
	 * The index stores where a face is as fractions of the photo, not as
	 * pixels, so the crop is done here once the preview's real size is known:
	 * scale the preview until the face (plus some margin) fills the frame,
	 * then slide it so the face sits in the middle.
	 */

	import * as api from '$lib/api';

	interface Props {
		path: string;
		bbox: [number, number, number, number];
		size?: number;
	}

	let { path, bbox, size = 72 }: Props = $props();

	let natural = $state<{ w: number; h: number } | null>(null);

	const style = $derived.by(() => {
		if (!natural) return 'opacity:0';
		const faceW = (bbox[2] - bbox[0]) * natural.w;
		const faceH = (bbox[3] - bbox[1]) * natural.h;
		const scale = size / (Math.max(faceW, faceH, 1) * 1.6);
		const cx = ((bbox[0] + bbox[2]) / 2) * natural.w * scale;
		const cy = ((bbox[1] + bbox[3]) / 2) * natural.h * scale;
		return `width:${natural.w * scale}px;height:${natural.h * scale}px;left:${size / 2 - cx}px;top:${size / 2 - cy}px`;
	});
</script>

<span class="crop" style:width="{size}px" style:height="{size}px">
	<img
		src={api.thumbnailUrl(path, 640)}
		alt=""
		decoding="async"
		{style}
		onload={(e) => {
			const img = e.currentTarget as HTMLImageElement;
			natural = { w: img.naturalWidth, h: img.naturalHeight };
		}}
	/>
</span>

<style>
	.crop {
		position: relative;
		display: inline-block;
		overflow: hidden;
		border-radius: 50%;
		background: var(--photo-mat);
		flex: none;
	}

	img {
		position: absolute;
		max-width: none;
	}
</style>
