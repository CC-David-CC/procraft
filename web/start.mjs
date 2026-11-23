window.procraftWebOS = new URLSearchParams(location.search).has('webos');

// Capture pen pressure, eraser and tilt before winit processes the event as mouse input.
for (const type of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel', 'pointerleave']) {
  addEventListener(type, event => {
    const pen = event.pointerType === 'pen' && type !== 'pointerleave' && type !== 'pointercancel';
    const pressure = pen ? (event.buttons ? event.pressure : 0) : -1;
    globalThis.procraftPen?.(pressure, (event.buttons & 32) !== 0, event.tiltX, event.tiltY);
  }, {capture:true, passive:true});
}

const canvas = document.getElementById('procraft_canvas');
canvas.addEventListener('dragover', event => event.preventDefault());
canvas.addEventListener('drop', async event => {
  event.preventDefault();
  for (const file of event.dataTransfer.files) {
    const bytes = new Uint8Array(await file.arrayBuffer());
    globalThis.procraftOpened?.({name:file.name, path:null, bytes});
  }
});

function chooseFiles({types}) {
  return new Promise(resolve => {
    const input = document.createElement('input');
    input.type = 'file';
    input.accept = (types ?? []).map(type => '.' + type).join(',');
    input.multiple = true;
    input.hidden = true;
    input.addEventListener('change', async () => {
      try {
        const files = await Promise.all(Array.from(input.files, async file => ({
          name: file.name, bytes: new Uint8Array(await file.arrayBuffer()),
        })));
        resolve(files);
      } catch {
        resolve(null);
      } finally {
        input.remove();
      }
    }, {once:true});
    input.addEventListener('cancel', () => { input.remove(); resolve(null); }, {once:true});
    document.body.append(input);
    input.click();
  });
}

async function download({name, bytes}) {
  const url = URL.createObjectURL(new Blob([bytes], {type:'application/octet-stream'}));
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  return {downloaded:true};
}

window.playgroundFiles ??= {open:chooseFiles, saveAs:download};

try {
  const bindings = await import('./procraft.js');
  await bindings.default();
  window.wasmBindings = bindings;
} catch (error) {
  const message = document.getElementById('procraft_loading');
  if (message && !message.hasAttribute('data-start-error')) {
    message.textContent = 'ProCraft could not start. ' + (error?.message ?? error);
    message.setAttribute('data-start-error', '');
  }
}
