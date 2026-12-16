import {test} from 'node:test';
import assert from 'node:assert/strict';
import {formatSize,isLargeUserMessage,textMetrics} from '../web/attachments.js';

test('textMetrics counts lines accurately including trailing newlines and UTF-8 bytes',()=>{
  assert.deepEqual(textMetrics(''),{lines:0,chars:0,bytes:0});
  assert.deepEqual(textMetrics('hello'),{lines:1,chars:5,bytes:5});
  assert.deepEqual(textMetrics('a\nb\n'),{lines:2,chars:4,bytes:4});
  assert.deepEqual(textMetrics('α\nβ'),{lines:2,chars:3,bytes:5});
});

test('isLargeUserMessage triggers on >=20 lines or >=1500 chars only',()=>{
  assert.equal(isLargeUserMessage(''),false);
  assert.equal(isLargeUserMessage(null),false);
  assert.equal(isLargeUserMessage(Array.from({length:19},()=>'line').join('\n')),false);
  assert.equal(isLargeUserMessage(Array.from({length:20},()=>'line').join('\n')),true);
  assert.equal(isLargeUserMessage('x'.repeat(1499)),false);
  assert.equal(isLargeUserMessage('x'.repeat(1500)),true);
});

test('formatSize formats bytes, kilobytes, and megabytes',()=>{
  assert.equal(formatSize(512),'512 B');
  assert.equal(formatSize(2048),'2 KB');
  assert.equal(formatSize(2*1024*1024),'2.0 MB');
});
