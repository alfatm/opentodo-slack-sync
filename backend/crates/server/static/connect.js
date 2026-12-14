// The connect page: the person allows Slack, then this script asks OpenTodo, with the person's own session, for an
// API token and hands it to the sync service. The token's secret lives only in a local variable of
// finishConnection: it is never written to the page, to storage or to the log.
//
// finishConnection is passed only to button() as a click handler and called nowhere else, so nothing connects
// without the person's click; web_tests checks this on the text of this file.
'use strict';

const BASE = '/api/slack-sync';

const SLACK_OUTCOMES = {
  denied: 'You did not allow access in Slack',
  failed: 'Slack did not answer, try again',
  scopes: 'Both permissions are needed: reading and changing To-dos',
};

function paragraph(text) {
  const node = document.createElement('p');
  node.textContent = text;
  return node;
}

function link(href, text) {
  const node = document.createElement('a');
  node.href = href;
  node.textContent = text;
  return node;
}

// The way out of the page: OpenTodo itself, on this same origin.
function openTodoLink() {
  return link('/', 'Go to OpenTodo');
}

function button(text, onClick) {
  const node = document.createElement('button');
  node.type = 'button';
  node.textContent = text;
  node.addEventListener('click', () => {
    node.disabled = true;
    onClick();
  });
  return node;
}

function show(...nodes) {
  document.getElementById('box').replaceChildren(...nodes);
}

function slackButton() {
  return button('Connect Slack', () => location.assign(BASE + '/slack/start'));
}

// The `error.code` of OpenTodo's refusal body, or the status when the body has none.
async function openTodoCode(response) {
  try {
    const body = await response.json();
    if (body && body.error && typeof body.error.code === 'string') {
      return body.error.code;
    }
  } catch (_) {
    // not OpenTodo's error shape
  }
  return 'HTTP ' + response.status;
}

// The `error` of this service's refusal body, or the status when the body has none.
async function serviceCode(response) {
  try {
    const body = await response.json();
    if (body && typeof body.error === 'string') {
      return body.error;
    }
  } catch (_) {
    // not this service's error shape
  }
  return 'HTTP ' + response.status;
}

// Deletes a token this page minted and could not hand over, so no unused token is left in the person's account.
// Best effort: a failure here changes nothing the person can act on.
async function revokeToken(tokenId) {
  try {
    await fetch('/api/v1/tokens/' + encodeURIComponent(tokenId), {
      method: 'DELETE',
      credentials: 'same-origin',
      headers: { Accept: 'application/json' },
    });
  } catch (_) {
    // the token stays; the person can delete it in OpenTodo
  }
}

// OpenTodo hands out a token only to a session that proved who it is in the last ten minutes. A person who signs
// in through the provider has no password to type: going through the provider again is their proof. That is a
// navigation, and OpenTodo returns from it to its own Settings, never here, so it happens in a window of its own
// that this page watches and closes once it is back on this origin.
function confirmButton() {
  return button('Confirm sign-in', () => {
    const popup = window.open('/api/v1/auth/oidc/start', '_blank');
    if (!popup) {
      show(paragraph('The browser did not open the confirmation window. Allow pop-ups for this site.'), confirmButton());
      return;
    }
    show(paragraph('Confirm sign-in in the window that opened…'));
    let ticks = 0;
    const timer = setInterval(() => {
      ticks += 1;
      let returned = false;
      let refused = false;
      try {
        // While the window is at the provider it is another origin and reading its address throws.
        const address = new URL(popup.location.href);
        returned = address.origin === location.origin && !address.pathname.startsWith('/api/');
        refused = returned && address.searchParams.has('error');
      } catch (_) {
        returned = false;
      }
      if (!returned && !popup.closed && ticks < 360) {
        return;
      }
      clearInterval(timer);
      if (!returned) {
        show(paragraph('Sign-in not confirmed.'), confirmButton());
        return;
      }
      popup.close();
      if (refused) {
        show(
          paragraph('This OpenTodo account is not linked to sign-in through a provider. Sign in to OpenTodo again and open this page within 10 minutes.'),
          openTodoLink(),
        );
        return;
      }
      show(paragraph('Sign-in confirmed.'), button('Finish connecting', finishConnection));
    }, 500);
  });
}

// Step 4: mint an OpenTodo token and hand it to the service. Runs only from a click on a button: nothing calls it
// when the page loads, so a page opened by someone else's link connects nothing.
async function finishConnection() {
  show(paragraph('Connecting…'));
  let created;
  try {
    created = await fetch('/api/v1/tokens', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ name: 'Slack To-dos sync' }),
    });
  } catch (_) {
    show(paragraph('Could not create an OpenTodo token: network'), openTodoLink());
    return;
  }
  if (created.status !== 201) {
    const code = await openTodoCode(created);
    if (created.status === 403 && code === 'reauth_required') {
      show(paragraph('OpenTodo asks to confirm sign-in: this is needed to grant access to your tasks.'), confirmButton());
      return;
    }
    show(paragraph('Could not create an OpenTodo token: ' + code), openTodoLink());
    return;
  }
  let minted;
  try {
    minted = await created.json();
  } catch (_) {
    minted = undefined;
  }
  const tokenId = minted && minted.token && typeof minted.token.id === 'string' ? minted.token.id : undefined;
  const secret = minted ? minted.secret : undefined;
  if (typeof secret !== 'string' || secret === '') {
    if (tokenId !== undefined) {
      await revokeToken(tokenId);
    }
    show(paragraph('Could not create an OpenTodo token: no_secret'), openTodoLink());
    return;
  }
  let saved;
  try {
    saved = await fetch(BASE + '/finish', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ token: secret }),
    });
  } catch (_) {
    if (tokenId !== undefined) {
      await revokeToken(tokenId);
    }
    show(paragraph('Could not save the connection: network'), openTodoLink());
    return;
  }
  if (saved.ok) {
    show(paragraph('Done. Your Slack To-dos will show up in your OpenTodo Inbox within a couple of minutes.'), openTodoLink());
    return;
  }
  const code = await serviceCode(saved);
  if (tokenId !== undefined) {
    await revokeToken(tokenId);
  }
  if (code === 'no_slack' || code === 'slack_expired') {
    show(paragraph('The Slack sign-in has expired'), slackButton());
    return;
  }
  show(paragraph('Could not save the connection: ' + code), openTodoLink());
}

async function main() {
  let me;
  try {
    me = await fetch('/api/v1/me', { credentials: 'same-origin', headers: { Accept: 'application/json' } });
  } catch (_) {
    show(paragraph('OpenTodo is unavailable, try again later'), openTodoLink());
    return;
  }
  if (me.status === 401) {
    show(paragraph('Sign in to OpenTodo first'), link('/', 'Sign in to OpenTodo'));
    return;
  }
  let user;
  try {
    user = me.ok ? (await me.json()).user : undefined;
  } catch (_) {
    user = undefined;
  }
  if (!user) {
    show(paragraph('OpenTodo is unavailable, try again later'), openTodoLink());
    return;
  }
  const who = user.name || user.email || '';
  document.getElementById('greeting').textContent = 'Hello, ' + who + '.';

  // `slack=ok` after Slack's redirect asks for nothing by itself: the status below decides what the page offers.
  const outcome = new URLSearchParams(location.search).get('slack');
  if (outcome !== null && Object.hasOwn(SLACK_OUTCOMES, outcome)) {
    show(paragraph(SLACK_OUTCOMES[outcome]), slackButton());
    return;
  }

  let status;
  try {
    const answer = await fetch(BASE + '/status', { credentials: 'same-origin', headers: { Accept: 'application/json' } });
    status = answer.ok ? await answer.json() : undefined;
  } catch (_) {
    status = undefined;
  }
  if (!status) {
    show(paragraph('The sync service is unavailable, try again later'), openTodoLink());
    return;
  }
  if (!status.slack) {
    show(slackButton());
    return;
  }
  const slackUser = typeof status.slack_user === 'string' ? status.slack_user : '';
  show(
    paragraph('Slack: ' + slackUser + ' → OpenTodo: ' + who),
    button('Finish connecting', finishConnection),
  );
}

main();
