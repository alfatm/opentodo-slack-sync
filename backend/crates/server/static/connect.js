// The connect page: the person allows Slack, then this script asks OpenTodo, with the person's own session, for an
// API token and hands it to the sync service. The token's secret lives only in a local variable of
// finishConnection: it is never written to the page, to storage or to the log.
//
// finishConnection is passed only to button() as a click handler and called nowhere else, so nothing connects
// without the person's click; web_tests checks this on the text of this file.
'use strict';

const BASE = '/api/slack-sync';

const SLACK_OUTCOMES = {
  denied: 'Вы не разрешили доступ в Slack',
  failed: 'Slack не ответил, попробуйте ещё раз',
  scopes: 'Нужны оба разрешения: чтение и изменение To-dos',
};

function paragraph(text) {
  const node = document.createElement('p');
  node.textContent = text;
  return node;
}

function link(href, text, newTab) {
  const node = document.createElement('a');
  node.href = href;
  node.textContent = text;
  if (newTab) {
    node.target = '_blank';
    node.rel = 'noopener';
  }
  return node;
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
  return button('Подключить Slack', () => location.assign(BASE + '/slack/start'));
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

// Step 4: mint an OpenTodo token and hand it to the service. Runs only from a click on a button: nothing calls it
// when the page loads, so a page opened by someone else's link connects nothing.
async function finishConnection() {
  show(paragraph('Подключаем…'));
  let created;
  try {
    created = await fetch('/api/v1/tokens', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ name: 'Slack To-dos sync' }),
    });
  } catch (_) {
    show(paragraph('Не удалось создать токен OpenTodo: network'));
    return;
  }
  if (created.status !== 201) {
    const code = await openTodoCode(created);
    if (created.status === 403 && code === 'reauth_required') {
      show(
        paragraph('OpenTodo просит подтвердить вход'),
        link('/api/v1/auth/oidc/start', 'Подтвердить вход', true),
        button('Повторить', finishConnection),
      );
      return;
    }
    show(paragraph('Не удалось создать токен OpenTodo: ' + code));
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
    show(paragraph('Не удалось создать токен OpenTodo: no_secret'));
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
    show(paragraph('Не удалось сохранить подключение: network'));
    return;
  }
  if (saved.ok) {
    show(paragraph('Готово. To-dos из Slack появятся в проекте «Slack» в течение пары минут.'));
    return;
  }
  const code = await serviceCode(saved);
  if (tokenId !== undefined) {
    await revokeToken(tokenId);
  }
  if (code === 'no_slack' || code === 'slack_expired') {
    show(paragraph('Вход в Slack устарел'), slackButton());
    return;
  }
  show(paragraph('Не удалось сохранить подключение: ' + code));
}

async function main() {
  let me;
  try {
    me = await fetch('/api/v1/me', { credentials: 'same-origin', headers: { Accept: 'application/json' } });
  } catch (_) {
    show(paragraph('OpenTodo недоступен, попробуйте позже'));
    return;
  }
  if (me.status === 401) {
    show(paragraph('Сначала войдите в OpenTodo'), link('/', 'Войти в OpenTodo', false));
    return;
  }
  let user;
  try {
    user = me.ok ? (await me.json()).user : undefined;
  } catch (_) {
    user = undefined;
  }
  if (!user) {
    show(paragraph('OpenTodo недоступен, попробуйте позже'));
    return;
  }
  const who = user.name || user.email || '';
  document.getElementById('greeting').textContent = 'Здравствуйте, ' + who + '!';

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
    show(paragraph('Сервис синхронизации недоступен, попробуйте позже'));
    return;
  }
  if (!status.slack) {
    show(slackButton());
    return;
  }
  const slackUser = typeof status.slack_user === 'string' ? status.slack_user : '';
  show(
    paragraph('Slack: ' + slackUser + ' → OpenTodo: ' + who),
    button('Завершить подключение', finishConnection),
  );
}

main();
