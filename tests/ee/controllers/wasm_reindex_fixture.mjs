import { readFile } from 'node:fs/promises';
import { resolve, sep } from 'node:path';
import * as ort from 'onnxruntime-web';
import { AutoTokenizer, env } from '@huggingface/transformers';

env.allowRemoteModels = false;
env.localModelPath = process.cwd() + sep;
env.useWasmCache = false;
ort.env.wasm.numThreads = 1;
ort.env.wasm.wasmPaths = resolve('node_modules/onnxruntime-web/dist') + sep;

const tokenizer = await AutoTokenizer.from_pretrained('model');
const session = await ort.InferenceSession.create(await readFile('model/onnx/model_int8.onnx'), {
  executionProviders: ['wasm'],
});
const input = tokenizer('document: title: A note about a green bicycle.', { truncation: true });
const feeds = Object.fromEntries(session.inputNames.map(name => {
  if (name === 'token_type_ids' && !input[name]) {
    return [name, new ort.Tensor('int64', new BigInt64Array(input.input_ids.size), input.input_ids.dims)];
  }
  const { type, data, dims } = input[name];
  return [name, new ort.Tensor(type, data, dims)];
}));
const { last_hidden_state: output } = await session.run(feeds);
const [, tokens, dimensions] = output.dims;
const mean = Float32Array.from({ length: dimensions }, (_, column) => {
  let sum = 0;
  for (let token = 0; token < tokens; token++) sum += output.data[token * dimensions + column];
  return sum / tokens;
});
const norm = Math.hypot(...mean);
const vector = mean.map(value => value / norm);
if (vector.length !== 384 || !vector.every(Number.isFinite)) throw new Error('invalid fixture vector');
console.log(JSON.stringify(Array.from(vector)));
