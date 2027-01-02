import { StringEnum } from '@earendil-works/pi-ai';
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { Type } from 'typebox';
import { fileURLToPath } from 'node:url';
import { wire } from './journal.mjs';

export default function (pi: ExtensionAPI, replacementBinding?: () => string | null | undefined) {
  wire(pi, Type.Object({
    status: StringEnum(['success', 'failure', 'needs_attention'] as const),
    summary: Type.String({ minLength: 1, maxLength: 256 }),
  }, { additionalProperties: false }), fileURLToPath(new URL('.', import.meta.url)), replacementBinding);
}
