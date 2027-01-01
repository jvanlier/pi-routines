import { StringEnum } from '@earendil-works/pi-ai';
import { Type } from 'typebox';
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { fileURLToPath } from 'node:url';
import { wire } from './protocol.mjs';

export default function (pi: ExtensionAPI) {
  wire(pi, Type.Object({
    status: StringEnum(['success', 'failure', 'needs_attention'] as const),
  }, { additionalProperties: false }), Type.Object({}, { additionalProperties: false }),
  fileURLToPath(new URL('.', import.meta.url)));
}
