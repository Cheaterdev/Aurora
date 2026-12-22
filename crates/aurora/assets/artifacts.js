// The slider and difference modes of the image comparison. Both are drawn on
// one canvas from the two pictures the page already shows side by side.
(function () {
  'use strict';

  // Larger pictures are scaled down before drawing, to stay within what a
  // browser allows for a canvas.
  var MAX_PIXELS = 16 * 1024 * 1024;

  function setUp(box) {
    var modes = box.querySelector('.artifact-modes');
    var sides = box.querySelector('.artifact-sides');
    var overlay = box.querySelector('.artifact-overlay');
    var divider = box.querySelector('.artifact-divider');
    var range = divider.querySelector('input[type="range"]');
    var canvas = box.querySelector('canvas');
    var status = box.querySelector('[role="status"]');
    var before = box.querySelector('[data-side="from"] img');
    var after = box.querySelector('[data-side="to"] img');
    var mode = 'side';

    function size() {
      var width = Math.max(before.naturalWidth, after.naturalWidth);
      var height = Math.max(before.naturalHeight, after.naturalHeight);
      var scale = Math.min(1, Math.sqrt(MAX_PIXELS / (width * height)));
      return {
        scale: scale,
        width: Math.max(1, Math.floor(width * scale)),
        height: Math.max(1, Math.floor(height * scale))
      };
    }

    function paint(context, image, scale) {
      context.drawImage(image, 0, 0, image.naturalWidth * scale, image.naturalHeight * scale);
    }

    function notes(at) {
      var text = [];
      if (before.naturalWidth !== after.naturalWidth || before.naturalHeight !== after.naturalHeight) {
        text.push('The sizes differ: ' + before.naturalWidth + ' x ' + before.naturalHeight +
          ' and ' + after.naturalWidth + ' x ' + after.naturalHeight + '.');
      }
      if (at.scale < 1) { text.push('Shown and compared at a reduced size.'); }
      return text;
    }

    function slider(context, at) {
      var x = Math.round(at.width * range.value / 100);
      var line = Math.max(1, Math.round(at.width / 400));
      context.clearRect(0, 0, at.width, at.height);
      context.save();
      context.beginPath();
      context.rect(0, 0, x, at.height);
      context.clip();
      paint(context, before, at.scale);
      context.restore();
      context.save();
      context.beginPath();
      context.rect(x, 0, at.width - x, at.height);
      context.clip();
      paint(context, after, at.scale);
      context.restore();
      context.fillStyle = '#000';
      context.fillRect(x - line, 0, line * 2, at.height);
      context.fillStyle = '#fff';
      context.fillRect(x - line / 2, 0, line, at.height);
      range.setAttribute('aria-valuetext', range.value + ' percent from the left');
    }

    function pixels(context, image, at) {
      context.clearRect(0, 0, at.width, at.height);
      paint(context, image, at.scale);
      return context.getImageData(0, 0, at.width, at.height);
    }

    // Black where the pictures agree; a change in transparency alone shows
    // as grey.
    function difference(context, at) {
      var a = pixels(context, before, at).data;
      var result = pixels(context, after, at);
      var b = result.data;
      var changed = 0;
      for (var i = 0; i < b.length; i += 4) {
        var red = Math.abs(a[i] - b[i]);
        var green = Math.abs(a[i + 1] - b[i + 1]);
        var blue = Math.abs(a[i + 2] - b[i + 2]);
        var alpha = Math.abs(a[i + 3] - b[i + 3]);
        if (red || green || blue || alpha) { changed += 1; }
        b[i] = Math.max(red, alpha);
        b[i + 1] = Math.max(green, alpha);
        b[i + 2] = Math.max(blue, alpha);
        b[i + 3] = 255;
      }
      context.putImageData(result, 0, 0);
      return changed === 0
        ? 'No pixels differ.'
        : changed + ' of ' + (b.length / 4) + ' pixels differ. Black means the same.';
    }

    function draw() {
      box.setAttribute('data-mode', mode);
      sides.hidden = mode !== 'side';
      overlay.hidden = mode === 'side';
      divider.hidden = mode !== 'slider';
      if (mode === 'side') { return; }
      var at = size();
      if (canvas.width !== at.width || canvas.height !== at.height) {
        canvas.width = at.width;
        canvas.height = at.height;
      }
      var context = canvas.getContext('2d', { willReadFrequently: true });
      var text = notes(at);
      if (mode === 'slider') {
        slider(context, at);
        canvas.setAttribute('aria-label', 'The two revisions overlaid, split by a divider');
      } else {
        text.unshift(difference(context, at));
        canvas.setAttribute('aria-label', 'Pixel difference between the two revisions');
      }
      // Rewriting the same words would make a screen reader repeat them.
      if (status.textContent !== text.join(' ')) { status.textContent = text.join(' '); }
    }

    // A file that is not really a picture leaves the modes hidden.
    Promise.all([before.decode(), after.decode()]).then(function () {
      modes.addEventListener('change', function (event) {
        mode = event.target.value;
        draw();
      });
      range.addEventListener('input', draw);
      modes.hidden = false;
      var checked = modes.querySelector('input:checked');
      mode = checked ? checked.value : 'side';
      draw();
    }, function () {
      var broken = document.createElement('p');
      broken.className = 'meta';
      broken.textContent = 'One of these pictures cannot be drawn, so only the side-by-side view is offered.';
      box.insertBefore(broken, sides);
    });
  }

  document.querySelectorAll('.artifact-compare').forEach(setUp);
})();
