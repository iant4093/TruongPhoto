// Plain-language descriptions of the on-device AI models, shared by Settings, the status drawer
// and Ask AI so people who do not know model names can still tell what each choice does.
import downloads from './aiDownloads.json';
import type { AiTier, ChatTier, OcrQuality } from '../types/api';

// The manifest test compares these totals with the pinned server files.
// Setup needs them before the admin dashboard is available.
export type DownloadId = keyof typeof downloads;

export function formatModelSize(bytes: number): string {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
  if (bytes >= 1e6) return `${Math.round(bytes / 1e6)} MB`;
  if (bytes >= 1e3) return `${Math.round(bytes / 1e3)} KB`;
  return `${bytes} B`;
}

export function downloadSize(...ids: DownloadId[]): string {
  return formatModelSize(ids.reduce((sum, id) => sum + downloads[id], 0));
}

export interface AiChoice<T extends string> {
  tier: T;
  /** Download this choice needs, or null when nothing has to be downloaded. */
  modelId: string | null;
  /** Short name shown on buttons and in status lines. */
  label: string;
  /** One sentence on what you get with this choice. */
  summary: string;
  /** Download size and the kind of computer it suits. */
  requirements: string;
}

/** Smart Search quality (vision model). Changing it re-analyzes the library in the background. */
export const SEARCH_QUALITY_CHOICES: ReadonlyArray<AiChoice<AiTier>> = [
  {
    tier: 'tier1',
    modelId: 'siglip2-base',
    label: 'Fast',
    summary: 'Finds everyday things like beaches, dogs or cars. Analyzes photos quickest.',
    requirements: `${downloadSize('siglip2-base')} download · any computer`,
  },
  {
    tier: 'tier2',
    modelId: 'siglip2-large',
    label: 'Balanced',
    summary: 'Better at telling similar scenes apart and at more specific searches.',
    requirements: `${downloadSize('siglip2-large')} download · 16 GB+ memory`,
  },
  {
    tier: 'tier3',
    modelId: 'siglip2-so400m',
    label: 'Best',
    summary: 'Most accurate search and auto-tags. Analyzing a large library takes longest.',
    requirements: `${downloadSize('siglip2-so400m')} download · 32 GB+ memory`,
  },
];

/** Ask AI assistant (chat model) that turns sentences into searches. */
export const ASK_AI_CHOICES: ReadonlyArray<AiChoice<ChatTier>> = [
  {
    tier: 'tier0',
    modelId: null,
    label: 'Basic',
    summary: 'Understands short requests like “dogs at the beach in 2024”. Instant.',
    requirements: 'No download',
  },
  {
    tier: 'tier1',
    modelId: 'gemma4-e2b',
    label: 'Fast',
    summary: 'Understands everyday sentences and follow-up questions.',
    requirements: `${downloadSize('gemma4-e2b')} download · 8 GB+ memory`,
  },
  {
    tier: 'tier2',
    modelId: 'gemma4-e4b',
    label: 'Smart',
    summary: 'Handles longer, more detailed questions with better answers.',
    requirements: `${downloadSize('gemma4-e4b')} download · 16 GB+ memory`,
  },
  {
    tier: 'tier2_plus',
    modelId: 'gemma4-12b',
    label: 'Smarter',
    summary:
      'Sharper answers to tricky questions, and it looks at the top photos to double-check results.',
    requirements: `${downloadSize('gemma4-12b')} download · 32 GB+ memory`,
  },
  {
    tier: 'tier3',
    modelId: 'gemma4-26b-a4b',
    label: 'Best',
    summary: 'Smartest answers, and it looks at the top photos to double-check results.',
    requirements: `${downloadSize('gemma4-26b-a4b')} download · 48 GB+ memory`,
  },
];

/** Ask AI choices that can look at photos to double-check results. */
const DOUBLE_CHECK_TIERS: ReadonlySet<ChatTier> = new Set<ChatTier>(['tier2_plus', 'tier3']);

export function askAiCanDoubleCheck(tier: ChatTier | null | undefined): boolean {
  return tier != null && DOUBLE_CHECK_TIERS.has(tier);
}

export interface TextQualityChoice {
  quality: OcrQuality;
  /** Text finder and text reader downloads this choice needs. */
  modelIds: readonly [string, string];
  label: string;
  summary: string;
  requirements: string;
}

/** Text in Photos quality (OCR models). Changing it re-reads text in the background. */
export const TEXT_QUALITY_CHOICES: ReadonlyArray<TextQualityChoice> = [
  {
    quality: 'standard',
    modelIds: ['pp-ocrv6-det', 'pp-ocrv6-rec'],
    label: 'Standard',
    summary: 'Reads clear text on signs, receipts, notes and screenshots. Quickest.',
    requirements: `${downloadSize('pp-ocrv6-det', 'pp-ocrv6-rec')} download · any computer`,
  },
  {
    quality: 'better',
    modelIds: ['pp-ocrv6-medium-det', 'pp-ocrv6-medium-rec'],
    label: 'Better',
    summary: 'Reads small, faded or tilted text more accurately. Takes a little longer per photo.',
    requirements: `${downloadSize('pp-ocrv6-medium-det', 'pp-ocrv6-medium-rec')} download · 8 GB+ memory`,
  },
];

export function textQualityChoice(quality: OcrQuality | null | undefined): TextQualityChoice {
  return TEXT_QUALITY_CHOICES.find((c) => c.quality === quality) ?? TEXT_QUALITY_CHOICES[0];
}

export type AiFeature = 'search' | 'people' | 'text' | 'askAi' | 'map';

export const AI_FEATURE_LABELS: Record<AiFeature, string> = {
  search: 'Smart Search',
  people: 'People',
  text: 'Text in Photos',
  askAi: 'Ask AI',
  map: 'Map',
};

export interface AiModelInfo {
  feature: AiFeature;
  /** Friendly name, e.g. "Smart Search · Best". */
  title: string;
  /** What this download does, in one sentence. */
  purpose: string;
}

const MODEL_INFO: Record<string, AiModelInfo> = {
  'siglip2-base': {
    feature: 'search',
    title: 'Smart Search · Fast',
    purpose: 'Lets you search photos by describing them and adds automatic tags.',
  },
  'siglip2-large': {
    feature: 'search',
    title: 'Smart Search · Balanced',
    purpose: 'Lets you search photos by describing them and adds automatic tags.',
  },
  'siglip2-so400m': {
    feature: 'search',
    title: 'Smart Search · Best',
    purpose: 'Lets you search photos by describing them and adds automatic tags.',
  },
  yunet: {
    feature: 'people',
    title: 'Face finder',
    purpose: 'Spots faces in your photos.',
  },
  'auraface-v1': {
    feature: 'people',
    title: 'Face matcher',
    purpose: 'Recognizes the same person across photos to build the People tab.',
  },
  'pp-ocrv6-det': {
    feature: 'text',
    title: 'Text finder · Standard',
    purpose: 'Spots words on signs, receipts, notes and screenshots.',
  },
  'pp-ocrv6-rec': {
    feature: 'text',
    title: 'Text reader · Standard',
    purpose: 'Reads the words it finds so you can search for them.',
  },
  'pp-ocrv6-medium-det': {
    feature: 'text',
    title: 'Text finder · Better',
    purpose: 'Spots words more reliably, including small or faded text.',
  },
  'pp-ocrv6-medium-rec': {
    feature: 'text',
    title: 'Text reader · Better',
    purpose: 'Reads the words it finds more accurately so searches find them.',
  },
  'gemma4-e2b': {
    feature: 'askAi',
    title: 'Ask AI · Fast',
    purpose: 'Understands everyday questions about your photos.',
  },
  'gemma4-e4b': {
    feature: 'askAi',
    title: 'Ask AI · Smart',
    purpose: 'Understands longer, more detailed questions about your photos.',
  },
  'qwen3.5-4b': {
    feature: 'askAi',
    title: 'Ask AI · Smart (alternative)',
    purpose: 'An alternative to Ask AI · Smart from a different model family.',
  },
  'gemma4-12b': {
    feature: 'askAi',
    title: 'Ask AI · Smarter',
    purpose: 'Sharper answers to tricky questions, and it looks at photos to double-check results.',
  },
  'gemma4-26b-a4b': {
    feature: 'askAi',
    title: 'Ask AI · Best',
    purpose: 'Smartest answers, and it looks at photos to double-check results.',
  },
  'world-basemap-pmtiles': {
    feature: 'map',
    title: 'Offline world map',
    purpose: 'More detailed map backgrounds without an internet connection.',
  },
};

/** Friendly description for a model id, falling back to its technical name. */
export function aiModelInfo(id: string, technicalName: string): AiModelInfo {
  return MODEL_INFO[id] ?? { feature: 'search', title: technicalName, purpose: '' };
}

export function searchQualityLabel(tier: AiTier | null | undefined): string {
  return SEARCH_QUALITY_CHOICES.find((c) => c.tier === tier)?.label ?? '—';
}

export function askAiLabel(tier: ChatTier | null | undefined): string {
  return ASK_AI_CHOICES.find((c) => c.tier === tier)?.label ?? '—';
}
