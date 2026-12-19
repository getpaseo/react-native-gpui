import React from 'react';
import { Image, View } from 'react-native';

const landscape =
  'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACgAAAAUCAYAAAD/Rn+7AAAAbUlEQVR4Ac3BsQ0CMRREwcfKdWwlRC7CRboIV0L0GwEhXYQucGKxMw8/X2+CiXCNy6pOku7FlwgnwolwIlxjk2fxq4Y5TWzwLO54FqeJcCKcCCfCiQ01zJ0a5rTGphrmH0Q4EU6Ea1y6F4lEuA8F/BDZN7wjvAAAAABJRU5ErkJggg==';
const portrait =
  'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABQAAAAoCAYAAAD+MdrbAAAAiUlEQVR4Aa3BwWnDUBQAwc2iOl4lObkIFakiVElOv5GEgA9G+CDwznzN988vIYltPJ3rwScec/JPYhKTmMQkJjGJSUxiEpOYxCQmsY2LORZXax/ukhdzLN6ZY3GXxCQmMYnJi7UP76x9uGvjYu3DJyQmMYlJTGISk5jEJCYxiUlMYhtPjzkpSOwPnE0RAb3bOK0AAAAASUVORK5CYII=';

const cases = [
  { id: 'contain-60x60', uri: landscape, mode: 'contain', w: 60, h: 60 },
  { id: 'contain-100x50', uri: landscape, mode: 'contain', w: 100, h: 50 },
  { id: 'contain-200x60', uri: landscape, mode: 'contain', w: 200, h: 60 },
  { id: 'contain-320x40', uri: landscape, mode: 'contain', w: 320, h: 40 },
  {
    id: 'contain-portrait-200x100',
    uri: portrait,
    mode: 'contain',
    w: 200,
    h: 100,
  },
  { id: 'cover-200x60', uri: landscape, mode: 'cover', w: 200, h: 60 },
  { id: 'stretch-60x60', uri: landscape, mode: 'stretch', w: 60, h: 60 },
] as const;

export default function ImageContainFixture() {
  return (
    <View style={{ padding: 8, gap: 8, alignItems: 'flex-start' }}>
      {cases.map(({ id, uri, mode, w, h }) => (
        <Image
          key={id}
          testID={id}
          source={{ uri }}
          resizeMode={mode}
          style={{ width: w, height: h, backgroundColor: '#dddddd' }}
        />
      ))}
    </View>
  );
}
